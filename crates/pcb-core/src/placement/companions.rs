//! Companion parts and the decoupling check (SPEC 13.1, 13.3).
//!
//! A chip's decoupling capacitors are its **companions**: they move with
//! it (13.2), and a cap that ends up far from its pin is reported.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::geometry::dist;
use crate::model::{is_ground_net_name, is_power_net_name, BoardSnapshot, Footprint, NetId, Pad};

/// Distances for companions and the decoupling check.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DecouplingConfig {
    /// A cap further than this from every rail pad has no owner.
    pub companion_max_mm: f64,
    /// A rail pin needs a cap on its rail within this distance.
    pub decap_max_mm: f64,
}

impl Default for DecouplingConfig {
    fn default() -> Self {
        Self { companion_max_mm: 10.0, decap_max_mm: 5.0 }
    }
}

/// One decoupling cap and the pin it serves.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecapLink {
    pub cap: String,
    /// The owning part, if one is close enough (or the cap's group says so).
    pub owner: Option<String>,
    /// The nearest rail pad of the owner (or of the nearest candidate when
    /// there is no owner), by pad number.
    pub pin: Option<String>,
    pub rail: NetId,
    /// Centre-to-centre distance from the cap's rail pad to `pin`.
    pub distance_mm: Option<f64>,
}

/// Every decoupling cap's owner (SPEC 13.1).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CompanionMap {
    pub owner_of: BTreeMap<String, String>,
    pub of_owner: BTreeMap<String, Vec<String>>,
    pub links: Vec<DecapLink>,
}

impl CompanionMap {
    pub fn link(&self, cap: &str) -> Option<&DecapLink> {
        self.links.iter().find(|l| l.cap == cap)
    }
}

/// A finding of the decoupling check (SPEC 13.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum DecouplingIssue {
    /// A rail pad with no cap on its rail within `decap_max_mm`.
    PinWithoutCap { reference: String, pad: String, rail: NetId, nearest_cap: Option<(String, f64)> },
    /// A companion further than `decap_max_mm` from its pin.
    CapFar { cap: String, owner: String, pin: String, distance_mm: f64 },
    /// A decoupling cap with no owner within `companion_max_mm`.
    CapUnowned { cap: String, rail: NetId },
}

impl DecouplingIssue {
    /// The part the marker sits on: the pad's part, or the cap.
    pub fn reference(&self) -> &str {
        match self {
            DecouplingIssue::PinWithoutCap { reference, .. } => reference,
            DecouplingIssue::CapFar { cap, .. } | DecouplingIssue::CapUnowned { cap, .. } => cap,
        }
    }

    /// `U201.18 (+3V3): nearest cap C203 at 7.8 mm`, as the DRC list shows it.
    pub fn describe(&self, board: &BoardSnapshot) -> String {
        let net = |n: &NetId| board.net_name(*n).unwrap_or("?").to_string();
        match self {
            DecouplingIssue::PinWithoutCap { reference, pad, rail, nearest_cap } => match nearest_cap {
                Some((c, d)) => format!("{reference}.{pad} ({}): nearest cap {c} at {d:.1} mm", net(rail)),
                None => format!("{reference}.{pad} ({}): no cap on this rail", net(rail)),
            },
            DecouplingIssue::CapFar { cap, owner, pin, distance_mm } => {
                format!("{cap}: {distance_mm:.1} mm from its pin {owner}.{pin}")
            }
            DecouplingIssue::CapUnowned { cap, rail } => format!("{cap} ({}): no owner nearby", net(rail)),
        }
    }
}

/// `C` followed by a digit.
fn cap_reference(r: &str) -> bool {
    let mut c = r.chars();
    c.next() == Some('C') && c.next().is_some_and(|d| d.is_ascii_digit())
}

fn ground_nets(board: &BoardSnapshot) -> BTreeSet<NetId> {
    board.nets.iter().filter(|(id, n)| **id != 0 && is_ground_net_name(n)).map(|(id, _)| *id).collect()
}

/// Whether a symbol pin name is a supply pin: `VDD`, `DVDD_10`, `VREG_AVDD`,
/// `VBUS`, `VIN`, `VOUT`, `+5V`, or a power-named net's name.
pub fn is_power_pin_function(f: &str) -> bool {
    let u = f.trim().to_ascii_uppercase();
    !u.is_empty()
        && (u.starts_with('+')
            || ["VDD", "VCC", "VBUS", "VIN", "VOUT", "VREG", "VBAT", "VSYS"].iter().any(|k| u.contains(k))
            || is_power_net_name(&u))
}

/// Rails (SPEC 13.1): power-named nets that are not ground, and nets a
/// two-pad capacitor joins to a ground net.
///
/// The second clause also needs a supply pin on the net, by its pin
/// function (`DVDD`, `VREG_AVDD`, `VBUS`, ...), when any pad on the net has
/// one: a debounce cap on a button line, an RC on an enable pin or a
/// crystal's load cap doesn't make its signal a rail. Nets with no pin
/// functions at all (older boards) keep the plain rule. Capacitors only: a
/// pull-down resistor would make its signal a rail.
pub fn rail_nets(board: &BoardSnapshot) -> BTreeSet<NetId> {
    let grounds = ground_nets(board);
    let mut out: BTreeSet<NetId> = board
        .nets
        .iter()
        .filter(|(id, n)| **id != 0 && is_power_net_name(n) && !grounds.contains(id))
        .map(|(id, _)| *id)
        .collect();
    let mut capped: BTreeSet<NetId> = BTreeSet::new();
    for fp in board.footprints.values().filter(|f| f.pads.len() == 2 && cap_reference(&f.reference)) {
        let (a, b) = (fp.pads[0].net_id, fp.pads[1].net_id);
        if grounds.contains(&a) && b != 0 && !grounds.contains(&b) {
            capped.insert(b);
        } else if grounds.contains(&b) && a != 0 && !grounds.contains(&a) {
            capped.insert(a);
        }
    }
    capped.retain(|n| !out.contains(n));
    if !capped.is_empty() {
        // Per net: (any pin function, any supply pin function).
        let mut seen: BTreeMap<NetId, (bool, bool)> = BTreeMap::new();
        for p in board.pads().filter(|p| capped.contains(&p.net_id) && !p.pin_function.is_empty()) {
            let e = seen.entry(p.net_id).or_default();
            e.0 = true;
            e.1 |= is_power_pin_function(&p.pin_function);
        }
        out.extend(capped.into_iter().filter(|n| seen.get(n).is_none_or(|(any, power)| !any || *power)));
    }
    out
}

/// The rail pad of a decoupling cap: two pads, a `C<digit>` reference, one
/// pad on ground and the other on a rail.
fn decap_rail_pad<'a>(fp: &'a Footprint, grounds: &BTreeSet<NetId>, rails: &BTreeSet<NetId>) -> Option<&'a Pad> {
    if fp.pads.len() != 2 || !cap_reference(&fp.reference) {
        return None;
    }
    let (a, b) = (&fp.pads[0], &fp.pads[1]);
    if grounds.contains(&a.net_id) && rails.contains(&b.net_id) {
        Some(b)
    } else if grounds.contains(&b.net_id) && rails.contains(&a.net_id) {
        Some(a)
    } else {
        None
    }
}

/// The decoupling caps of the board and their rail pads.
pub fn decoupling_caps(board: &BoardSnapshot) -> Vec<(&Footprint, &Pad)> {
    let grounds = ground_nets(board);
    let rails = rail_nets(board);
    board.footprints.values().filter_map(|f| decap_rail_pad(f, &grounds, &rails).map(|p| (f, p))).collect()
}

/// `fp`'s pad on `rail` nearest `at`, and its distance.
fn nearest_rail_pad(fp: &Footprint, rail: NetId, at: [f64; 2]) -> Option<(&Pad, f64)> {
    fp.pads
        .iter()
        .filter(|p| p.net_id == rail)
        .map(|p| (p, dist(p.position, at)))
        .min_by(|a, b| a.1.total_cmp(&b.1))
}

/// Find every decoupling cap's owner (SPEC 13.1).
pub fn companions(board: &BoardSnapshot, cfg: &DecouplingConfig) -> CompanionMap {
    let big = |f: &&Footprint| f.pads.len() >= 3;
    let mut map = CompanionMap::default();
    for (cap, rp) in decoupling_caps(board) {
        let group_big: Vec<&Footprint> = match &cap.group {
            Some(g) => board.footprints.values().filter(big).filter(|f| f.group.as_ref() == Some(g)).collect(),
            None => Vec::new(),
        };
        let mut link = DecapLink { cap: cap.reference.clone(), owner: None, pin: None, rail: rp.net_id, distance_mm: None };
        if group_big.len() == 1 {
            // The group's one chip owns its caps, wherever they sit.
            let o = group_big[0];
            link.owner = Some(o.reference.clone());
            if let Some((p, d)) = nearest_rail_pad(o, rp.net_id, rp.position) {
                link.pin = Some(p.pad_number.clone());
                link.distance_mm = Some(d);
            }
        } else {
            // A grouped cap is only claimed inside its group.
            let best = board
                .footprints
                .values()
                .filter(big)
                .filter(|f| cap.group.is_none() || f.group == cap.group)
                .filter_map(|f| nearest_rail_pad(f, rp.net_id, rp.position).map(|(p, d)| (f, p, d)))
                .min_by(|a, b| a.2.total_cmp(&b.2).then_with(|| a.0.reference.cmp(&b.0.reference)));
            if let Some((f, p, d)) = best {
                link.pin = Some(p.pad_number.clone());
                link.distance_mm = Some(d);
                if d <= cfg.companion_max_mm {
                    link.owner = Some(f.reference.clone());
                }
            }
        }
        if let Some(o) = &link.owner {
            map.owner_of.insert(link.cap.clone(), o.clone());
            map.of_owner.entry(o.clone()).or_default().push(link.cap.clone());
        }
        map.links.push(link);
    }
    map
}

/// The decoupling check (SPEC 13.3).
pub fn decoupling_report(board: &BoardSnapshot, cfg: &DecouplingConfig) -> Vec<DecouplingIssue> {
    let rails = rail_nets(board);
    let caps = decoupling_caps(board);
    let map = companions(board, cfg);
    let mut out = Vec::new();
    for fp in board.footprints.values() {
        if fp.pads.len() < 3 || fp.value.to_ascii_uppercase().contains("DNP") {
            continue;
        }
        for p in fp.pads.iter().filter(|p| rails.contains(&p.net_id)) {
            // Regulators' and switches' own inputs are left to the user.
            if fp.pads.len() <= 3 && fp.pads.iter().filter(|q| q.net_id == p.net_id).count() == 1 {
                continue;
            }
            let nearest = caps
                .iter()
                .filter(|(_, cp)| cp.net_id == p.net_id)
                .map(|(c, cp)| (c.reference.clone(), dist(cp.position, p.position)))
                .min_by(|a, b| a.1.total_cmp(&b.1));
            if nearest.as_ref().is_some_and(|(_, d)| *d <= cfg.decap_max_mm) {
                continue;
            }
            out.push(DecouplingIssue::PinWithoutCap {
                reference: fp.reference.clone(),
                pad: p.pad_number.clone(),
                rail: p.net_id,
                nearest_cap: nearest,
            });
        }
    }
    for l in &map.links {
        match (&l.owner, &l.pin, l.distance_mm) {
            (Some(owner), Some(pin), Some(d)) if d > cfg.decap_max_mm => out.push(DecouplingIssue::CapFar {
                cap: l.cap.clone(),
                owner: owner.clone(),
                pin: pin.clone(),
                distance_mm: d,
            }),
            (None, _, _) => out.push(DecouplingIssue::CapUnowned { cap: l.cap.clone(), rail: l.rail }),
            _ => {}
        }
    }
    out
}

/// The parts that move with `refs` (SPEC 13.2): their companions and
/// their group members, not already in `refs`, sorted.
pub fn followers(board: &BoardSnapshot, map: &CompanionMap, refs: &BTreeSet<String>) -> Vec<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    for r in refs {
        out.extend(map.of_owner.get(r).into_iter().flatten().cloned());
        if let Some(g) = board.footprints.get(r).and_then(|f| f.group.as_ref()) {
            out.extend(board.footprints.values().filter(|f| f.group.as_ref() == Some(g)).map(|f| f.reference.clone()));
        }
    }
    out.retain(|r| !refs.contains(r));
    out.into_iter().collect()
}

/// Where a part sits: origin, rotation and side.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PartPose {
    pub position: [f64; 2],
    pub rotation_deg: f64,
    pub layer: crate::model::LayerId,
}

impl PartPose {
    pub fn of(fp: &Footprint) -> Self {
        Self { position: fp.position, rotation_deg: fp.rotation_deg, layer: fp.layer }
    }
}

/// Where `follower` lands when a part moves from `from` to `to` (SPEC
/// 13.2): the same rigid transform about the part's origin. A change of
/// side mirrors left to right about the origin first (as a viewer flip
/// does: x and angles negated, side swapped), then the turn and the move.
pub fn follow_pose(from: PartPose, to: PartPose, follower: PartPose) -> PartPose {
    let mut v = [follower.position[0] - from.position[0], follower.position[1] - from.position[1]];
    let mut rot = follower.rotation_deg;
    let mut layer = follower.layer;
    let mut base = from.rotation_deg;
    let side = |l: crate::model::LayerId| matches!(l, crate::model::LayerId::FCu | crate::model::LayerId::BCu);
    if side(from.layer) && side(to.layer) && from.layer != to.layer {
        v[0] = -v[0];
        rot = -rot;
        base = -base;
        layer = layer.flip_side();
    }
    let turn = to.rotation_deg - base;
    let (s, c) = crate::transform::sin_cos_deg(turn);
    // Positive angles turn counter-clockwise on screen (y down): (1, 0) -> (0, -1) at 90°.
    let v = [v[0] * c + v[1] * s, -v[0] * s + v[1] * c];
    PartPose {
        position: [to.position[0] + v[0], to.position[1] + v[1]],
        rotation_deg: crate::transform::normalize_deg(rot + turn),
        layer,
    }
}

/// Moved caps that end up further than `decap_max_mm` from their pin
/// (SPEC 13.3: a warning while dragging). `moved` holds parts at their
/// new poses; the owner's pads are taken from `moved` when it moved too.
pub fn decoupling_far(
    board: &BoardSnapshot,
    map: &CompanionMap,
    cfg: &DecouplingConfig,
    moved: &[Footprint],
) -> Vec<(String, String, f64)> {
    let mut out = Vec::new();
    for cap in moved {
        let Some(link) = map.link(&cap.reference) else { continue };
        let Some(owner) = &link.owner else { continue };
        let Some(rp) = cap.pads.iter().find(|p| p.net_id == link.rail) else { continue };
        let ofp = moved.iter().find(|f| &f.reference == owner).or_else(|| board.footprints.get(owner));
        if let Some((_, d)) = ofp.and_then(|o| nearest_rail_pad(o, link.rail, rp.position)) {
            if d > cfg.decap_max_mm {
                out.push((cap.reference.clone(), owner.clone(), d));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{LayerId, PadShape};

    fn pad(r: &str, n: &str, net: NetId, at: [f64; 2]) -> Pad {
        Pad {
            id: crate::ids::fnv1a64(&format!("{r}.{n}")),
            footprint_ref: r.into(),
            pad_number: n.into(),
            net_id: net,
            local_position: at,
            local_rotation_deg: 0.0,
            position: at,
            size_mm: [0.5, 0.5],
            rotation_deg: 0.0,
            shape: PadShape::Rect,
            layers: vec![LayerId::FCu],
            pin_function: String::new(),
        }
    }

    fn fp(r: &str, value: &str, pads: Vec<(&str, NetId, [f64; 2])>) -> Footprint {
        Footprint {
            reference: r.into(),
            kicad_uuid: Some(format!("uuid-{r}")),
            value: value.into(),
            position: [0.0, 0.0],
            rotation_deg: 0.0,
            layer: LayerId::FCu,
            pads: pads.into_iter().map(|(n, net, at)| pad(r, n, net, at)).collect(),
            graphics: vec![],
            locked: false,
            group: None,
        }
    }

    const GND: NetId = 1;
    const V33: NetId = 2;
    const DVDD: NetId = 3;
    const SIG: NetId = 4;

    fn board(parts: Vec<Footprint>) -> BoardSnapshot {
        let mut b = BoardSnapshot::default();
        for (id, n) in [(GND, "GND"), (V33, "+3V3"), (DVDD, "/Core and Bus/DVDD"), (SIG, "/D0")] {
            b.nets.insert(id, n.into());
        }
        for f in parts {
            b.footprints.insert(f.reference.clone(), f);
        }
        b
    }

    fn chip(r: &str, x: f64) -> Footprint {
        fp(r, "74LVC", vec![("1", V33, [x, 0.0]), ("2", GND, [x, 2.0]), ("3", SIG, [x, 4.0]), ("4", V33, [x, 20.0])])
    }

    fn cap(r: &str, rail: NetId, at: [f64; 2]) -> Footprint {
        fp(r, "100n", vec![("1", rail, at), ("2", GND, [at[0], at[1] + 1.0])])
    }

    #[test]
    fn ground_and_rail_detection() {
        for n in ["GND", "/x/gnd", "VSS", "0V", "AGND", "GNDA", "DGND", "GND_ISO"] {
            assert!(is_ground_net_name(n), "{n}");
        }
        for n in ["+3V3", "VCC", "/GNDX_SIG", "/D0"] {
            assert_eq!(is_ground_net_name(n), n == "/GNDX_SIG", "{n}");
        }
        let b = board(vec![cap("C1", DVDD, [0.0, 0.0])]);
        // +3V3 by name, DVDD through the cap; GND and /D0 are not rails.
        assert_eq!(rail_nets(&b), BTreeSet::from([V33, DVDD]));
        // A cap on a signal whose chip pin is a GPIO doesn't make it a rail;
        // one on a DVDD pin does.
        let mut u = chip("U1", 0.0);
        u.pads[2].pin_function = "GPIO38".into();
        let b = board(vec![u.clone(), cap("C1", SIG, [0.0, 4.0])]);
        assert!(!rail_nets(&b).contains(&SIG));
        u.pads[2].pin_function = "DVDD_10".into();
        let b = board(vec![u, cap("C1", SIG, [0.0, 4.0])]);
        assert!(rail_nets(&b).contains(&SIG));
    }

    #[test]
    fn owner_is_the_nearest_rail_pad_within_reach() {
        // U1 at x=0 and U2 at x=6 share +3V3; C1 sits by U2's pin 1.
        let b = board(vec![chip("U1", 0.0), chip("U2", 6.0), cap("C1", V33, [5.0, 0.0]), cap("C9", V33, [40.0, 0.0])]);
        let m = companions(&b, &DecouplingConfig::default());
        assert_eq!(m.owner_of.get("C1").map(String::as_str), Some("U2"));
        let l = m.link("C1").unwrap();
        assert_eq!((l.pin.as_deref(), l.distance_mm), (Some("1"), Some(1.0)));
        assert!(!m.owner_of.contains_key("C9"));
        assert_eq!(m.of_owner["U2"], vec!["C1"]);
    }

    #[test]
    fn group_overrides_distance() {
        let mut u1 = chip("U1", 0.0);
        let mut far = cap("C5", V33, [50.0, 0.0]);
        let mut near = cap("C6", V33, [7.0, 0.0]);
        u1.group = Some("g".into());
        far.group = Some("g".into());
        near.group = Some("h".into()); // grouped elsewhere: not claimed by U2
        let b = board(vec![u1, chip("U2", 6.0), far, near]);
        let m = companions(&b, &DecouplingConfig::default());
        assert_eq!(m.owner_of.get("C5").map(String::as_str), Some("U1"));
        assert!(!m.owner_of.contains_key("C6"));
        let f = followers(&b, &m, &BTreeSet::from(["U1".to_string()]));
        assert_eq!(f, vec!["C5"]);
    }

    #[test]
    fn report_pins_far_and_unowned() {
        // U1's pin 1 has C1 at 1 mm; pin 4 (20 mm away) has none near.
        let b = board(vec![chip("U1", 0.0), cap("C1", V33, [1.0, 0.0]), cap("C2", V33, [0.0, 27.0]), cap("C3", V33, [80.0, 0.0])]);
        let r = decoupling_report(&b, &DecouplingConfig::default());
        assert!(r.contains(&DecouplingIssue::PinWithoutCap {
            reference: "U1".into(),
            pad: "4".into(),
            rail: V33,
            nearest_cap: Some(("C2".into(), 7.0)),
        }));
        assert!(!r.iter().any(|i| matches!(i, DecouplingIssue::PinWithoutCap { pad, .. } if pad == "1")));
        assert!(r.contains(&DecouplingIssue::CapFar { cap: "C2".into(), owner: "U1".into(), pin: "4".into(), distance_mm: 7.0 }));
        assert!(r.contains(&DecouplingIssue::CapUnowned { cap: "C3".into(), rail: V33 }));
        assert_eq!(r[0].describe(&b), "U1.4 (+3V3): nearest cap C2 at 7.0 mm");
    }

    #[test]
    fn small_parts_single_rail_pads_and_dnp_are_skipped() {
        let reg = fp("U9", "LDO", vec![("1", V33, [0.0, 0.0]), ("2", GND, [1.0, 0.0]), ("3", DVDD, [2.0, 0.0])]);
        let dnp = fp("U8", "MCU DNP", vec![("1", V33, [9.0, 0.0]), ("2", GND, [9.0, 1.0]), ("3", V33, [9.0, 2.0])]);
        let b = board(vec![reg, dnp, cap("C1", DVDD, [30.0, 0.0])]);
        let r = decoupling_report(&b, &DecouplingConfig::default());
        assert!(!r.iter().any(|i| matches!(i, DecouplingIssue::PinWithoutCap { .. })), "{r:?}");
    }

    #[test]
    fn followers_keep_their_place_through_turns_and_flips() {
        use crate::model::LayerId::{BCu, FCu};
        let p = |x, y, r, l| PartPose { position: [x, y], rotation_deg: r, layer: l };
        // A cap 2 mm right of a chip; the chip moves 10 mm and turns 90°.
        let f = follow_pose(p(0.0, 0.0, 0.0, FCu), p(10.0, 0.0, 90.0, FCu), p(2.0, 0.0, 0.0, FCu));
        assert!((f.position[0] - 10.0).abs() < 1e-9 && (f.position[1] + 2.0).abs() < 1e-9, "{f:?}");
        assert_eq!(f.rotation_deg, 90.0);
        // A cap under a top chip on B.Cu: flipping the chip brings it to the top, mirrored.
        let f = follow_pose(p(0.0, 0.0, 0.0, FCu), p(0.0, 0.0, 0.0, BCu), p(2.0, 1.0, 30.0, BCu));
        assert_eq!(f.layer, FCu);
        assert!((f.position[0] + 2.0).abs() < 1e-9 && (f.position[1] - 1.0).abs() < 1e-9, "{f:?}");
        assert_eq!(f.rotation_deg, 330.0);
        // Pin distance is kept.
        let from = p(5.0, 5.0, 0.0, FCu);
        let to = p(20.0, 3.0, 270.0, BCu);
        let c = p(8.0, 9.0, 0.0, FCu);
        let f = follow_pose(from, to, c);
        assert!((dist(f.position, to.position) - dist(c.position, from.position)).abs() < 1e-9);
    }

    #[test]
    fn dragging_a_cap_away_warns() {
        let b = board(vec![chip("U1", 0.0), cap("C1", V33, [1.0, 0.0])]);
        let cfg = DecouplingConfig::default();
        let m = companions(&b, &cfg);
        let mut moved = b.footprints["C1"].clone();
        for p in &mut moved.pads {
            p.position[0] += 8.0;
        }
        let w = decoupling_far(&b, &m, &cfg, &[moved]);
        assert_eq!(w.len(), 1);
        assert_eq!((w[0].0.as_str(), w[0].1.as_str()), ("C1", "U1"));
        assert!((w[0].2 - 9.0).abs() < 1e-9);
    }
}
