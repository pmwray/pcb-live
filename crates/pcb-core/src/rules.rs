//! Net classes (SPEC 11.6), differential pairs (SPEC 12.2) and DRC
//! markers (SPEC 11.9).

use serde::{Deserialize, Serialize};

use crate::model::{is_power_net_name, BoardSnapshot, ItemId, LayerId, NetId};

/// Routing sizes for the nets a pattern matches.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NetClass {
    pub name: String,
    /// Comma-separated globs (`*`, `?`, case-insensitive), matched against
    /// the full net name and the part after the last `/`. `@power` matches
    /// every power-named net.
    pub pattern: String,
    pub trace_width_mm: f64,
    pub clearance_mm: f64,
    pub via_diameter_mm: f64,
    pub via_drill_mm: f64,
    /// Gap between the two tracks of a differential pair in this class;
    /// `None`: the class has no pairs (SPEC 12.2).
    #[serde(default)]
    pub diff_pair_gap_mm: Option<f64>,
}

impl NetClass {
    /// The default list: power nets get wider tracks.
    pub fn defaults() -> Vec<NetClass> {
        vec![NetClass {
            name: "Power".into(),
            pattern: "@power".into(),
            trace_width_mm: 0.4,
            clearance_mm: 0.2,
            via_diameter_mm: 0.8,
            via_drill_mm: 0.4,
            diff_pair_gap_mm: None,
        }]
    }

    pub fn matches(&self, net_name: &str) -> bool {
        let short = net_name.rsplit('/').next().unwrap_or(net_name);
        self.pattern.split(',').map(str::trim).filter(|p| !p.is_empty()).any(|p| {
            if p.eq_ignore_ascii_case("@power") {
                is_power_net_name(net_name)
            } else {
                glob(p, net_name) || glob(p, short)
            }
        })
    }

    /// The first class in `classes` matching `net_name`.
    pub fn find<'a>(classes: &'a [NetClass], net_name: &str) -> Option<&'a NetClass> {
        classes.iter().find(|c| c.matches(net_name))
    }
}

/// Suffix pairs that make two nets a differential pair, P first.
const PAIR_SUFFIXES: [(&str, &str); 5] = [("D+", "D-"), ("DP", "DM"), ("_P", "_N"), ("+", "-"), ("P", "N")];

/// The base of `name` and whether it is the P side, when it ends in one of
/// the pair suffixes.
fn pair_base(name: &str) -> Vec<(String, bool)> {
    let up = name.to_uppercase();
    let mut out = Vec::new();
    for (p, n) in PAIR_SUFFIXES {
        if let Some(b) = up.strip_suffix(p) {
            out.push((format!("{b}|{p}{n}"), true));
        }
        if let Some(b) = up.strip_suffix(n) {
            out.push((format!("{b}|{p}{n}"), false));
        }
    }
    out
}

/// Differential pairs (P, N): nets of a class with a pair gap whose names
/// differ only by a pair suffix (SPEC 12.2), each net in one pair at most.
pub fn diff_pairs(board: &BoardSnapshot, classes: &[NetClass]) -> Vec<(NetId, NetId)> {
    use std::collections::BTreeMap;
    let mut sides: BTreeMap<String, (Vec<NetId>, Vec<NetId>)> = BTreeMap::new();
    for (id, name) in &board.nets {
        if *id == 0 || name.is_empty() {
            continue;
        }
        let Some(class) = NetClass::find(classes, name) else { continue };
        if class.diff_pair_gap_mm.is_none() {
            continue;
        }
        for (base, p) in pair_base(name) {
            let e = sides.entry(format!("{}|{base}", class.name)).or_default();
            if p { e.0.push(*id) } else { e.1.push(*id) }
        }
    }
    let mut used = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for (ps, ns) in sides.values() {
        if let ([p], [n]) = (ps.as_slice(), ns.as_slice()) {
            if p != n && !used.contains(p) && !used.contains(n) {
                used.insert(*p);
                used.insert(*n);
                out.push((*p, *n));
            }
        }
    }
    out
}

/// Case-insensitive glob with `*` (any run) and `?` (one character).
pub fn glob(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DrcKind {
    /// Copper of two nets closer than their clearance.
    Clearance,
    /// Copper closer than the edge clearance to the board outline.
    Edge,
    /// A pad of a plane net that the plane does not reach (SPEC 12.7).
    Unconnected,
    /// A rail pin without a nearby cap, or a cap far from its pin or with
    /// no owner (SPEC 13.3). A warning.
    Decoupling,
    /// A confirmed part-table rule the part misses (SPEC 14.8a). A warning.
    PartRule,
}

impl DrcKind {
    /// Warnings are drawn and listed, but not counted as violations.
    pub fn is_warning(&self) -> bool {
        matches!(self, DrcKind::Decoupling | DrcKind::PartRule)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DrcMarker {
    pub kind: DrcKind,
    pub a: ItemId,
    pub b: Option<ItemId>,
    pub layer: LayerId,
    pub at: [f64; 2],
    pub gap_mm: f64,
    pub required_mm: f64,
    /// What the DRC list shows after the kind, when the items alone don't
    /// say it (`U201.18 (+3V3): nearest cap C203 at 7.8 mm`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_pairs_by_suffix() {
        let mut b = BoardSnapshot::default();
        for (id, n) in [(1, "/USB_DP"), (2, "/USB_DM"), (3, "/HOST_D+"), (4, "/HOST_D-"), (5, "/A0"), (6, "/LVDS_P"), (7, "/LVDS_N")] {
            b.nets.insert(id, n.into());
        }
        let usb = NetClass {
            name: "USB".into(),
            pattern: "*USB*,*HOST_D?".into(),
            diff_pair_gap_mm: Some(0.2),
            ..NetClass::defaults().remove(0)
        };
        let pairs = diff_pairs(&b, &[usb]);
        assert_eq!(pairs, vec![(3, 4), (1, 2)]);
    }

    #[test]
    fn globs_and_power_classes() {
        assert!(glob("D*", "D12"));
        assert!(glob("/bus/A?", "/BUS/A7"));
        assert!(!glob("A?", "A12"));
        assert!(glob("*CLK*", "/cpu/CPU_CLK_7M"));
        let c = &NetClass::defaults()[0];
        assert!(c.matches("+5V") && c.matches("GND") && !c.matches("D3"));
        let bus = NetClass { pattern: "D*, A?".into(), ..c.clone() };
        assert!(bus.matches("/core/D10") && bus.matches("A3") && !bus.matches("A10"));
    }
}
