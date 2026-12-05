//! Net classes (SPEC 11.6) and DRC markers (SPEC 11.9).

use serde::{Deserialize, Serialize};

use crate::model::{is_power_net_name, ItemId, LayerId};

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
}

#[cfg(test)]
mod tests {
    use super::*;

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
