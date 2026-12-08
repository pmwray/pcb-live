//! Part requirement tables and their check (SPEC 14.8a).
//!
//! A table holds the rules a datasheet sets for one part number or one
//! part: caps per rail pin, a bulk cap, strapping pins and rail voltages.
//! Rows are drafted (by hand, or by the assistant from a datasheet) and
//! start unconfirmed; code checks confirmed rows only. Tables live in the
//! board's sidecar file, `<board>.pcblive.json` ([`Sidecar`]).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::geometry::dist;
use crate::model::{is_ground_net_name, is_power_net_name, BoardSnapshot, Footprint, NetId, Pad};
use crate::placement::{rail_nets, DecouplingConfig};

/// The sidecar file's current version.
pub const SIDECAR_VERSION: u32 = 1;

/// `<board>.pcblive.json`: what pcb-live keeps beside a board.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sidecar {
    #[serde(default = "sidecar_version")]
    pub version: u32,
    #[serde(default)]
    pub part_rules: Vec<PartRules>,
}

fn sidecar_version() -> u32 {
    SIDECAR_VERSION
}

impl Default for Sidecar {
    fn default() -> Self {
        Self { version: SIDECAR_VERSION, part_rules: Vec::new() }
    }
}

/// The sidecar file name for a board file name: `a.kicad_pcb` gives
/// `a.pcblive.json`.
pub fn sidecar_name(board_file: &str) -> String {
    let stem = board_file.strip_suffix(".kicad_pcb").unwrap_or(board_file);
    format!("{stem}.pcblive.json")
}

/// One part's (or one part number's) rules.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PartRules {
    /// A reference (`U201`), or a value or part number (`74LVC16373`) that
    /// every part whose value contains it follows.
    pub reference_or_value: String,
    #[serde(default)]
    pub rules: Vec<PartRule>,
    /// Where the rules came from, such as the datasheet's file name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Pin names from the datasheet's pinout table, for pads the board
    /// gives no pin name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pins: Option<PinMap>,
}

/// A part's pin names from a datasheet's pinout table: pad number to pin
/// name, and where they came from.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct PinMap {
    /// `the LQFP48 column of the pinout table, p. 28`.
    pub from: String,
    pub names: BTreeMap<String, String>,
}

/// `fp` with each pad the board gives no pin name named from `pins`; `fp`
/// itself when there is nothing to name.
pub fn with_pin_names<'a>(fp: &'a Footprint, pins: Option<&PinMap>) -> Cow<'a, Footprint> {
    let Some(pins) = pins.filter(|m| fp.pads.iter().any(|p| p.pin_function.trim().is_empty() && m.names.contains_key(&p.pad_number))) else {
        return Cow::Borrowed(fp);
    };
    let mut named = fp.clone();
    for p in named.pads.iter_mut().filter(|p| p.pin_function.trim().is_empty()) {
        if let Some(n) = pins.names.get(&p.pad_number) {
            p.pin_function = n.clone();
        }
    }
    Cow::Owned(named)
}

impl PartRules {
    /// Whether `fp` follows this table: its reference, or its value
    /// containing the key (3 characters or more), case aside.
    pub fn applies_to(&self, fp: &Footprint) -> bool {
        let key = self.reference_or_value.trim();
        if key.is_empty() {
            return false;
        }
        if fp.reference.eq_ignore_ascii_case(key) {
            return true;
        }
        let (k, v) = (key.to_ascii_uppercase(), fp.value.to_ascii_uppercase());
        k.len() >= 3 && v.contains(&k)
    }
}

/// One rule, with the datasheet sentence it came from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PartRule {
    pub kind: PartRuleKind,
    #[serde(default)]
    pub quote: String,
    /// The datasheet page (1-based), 0 when unknown.
    #[serde(default)]
    pub page: u32,
    /// Only confirmed rules are checked.
    #[serde(default)]
    pub confirmed: bool,
}

/// What a rule asks for. Rails are named by a glob (`*` and `?`, case
/// aside) matched against a pad's pin name (`IOVDD`) or its net's name,
/// in full or after the last `/`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum PartRuleKind {
    /// Every pin on the rail needs `min_count` caps of its own within
    /// `max_mm` (Section 13's distance when `None`). `value` (`100n`, or
    /// alternatives such as `10n/22n`) limits which caps count.
    CapsPerRailPin {
        rail_glob: String,
        min_count: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_mm: Option<f64>,
    },
    /// Each rail needs a cap of at least `min_uf` within `max_mm` of one of
    /// its pins (the companion distance when `None`).
    BulkCap {
        rail_glob: String,
        min_uf: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_mm: Option<f64>,
    },
    /// A pin (by number or pin name) tied or pulled to a level. `via` is the
    /// pull resistor's value (`10k`) when the datasheet names one.
    StrapPin {
        pad: String,
        level: StrapLevel,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<String>,
    },
    /// The rail's voltage, read from its net name (`+3V3`, `1V1`), must be
    /// within `min_v..=max_v`. Rails with no voltage in their name pass.
    RailVoltage { rail_glob: String, min_v: f64, max_v: f64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StrapLevel {
    High,
    Low,
    Float,
}

impl StrapLevel {
    pub fn word(self) -> &'static str {
        match self {
            StrapLevel::High => "high",
            StrapLevel::Low => "low",
            StrapLevel::Float => "floating",
        }
    }
}

impl PartRuleKind {
    /// `1 × 100n per VDD pin within 5 mm`, for tables and markers.
    pub fn describe(&self) -> String {
        let within = |m: &Option<f64>| m.map(|m| format!(" within {m} mm")).unwrap_or_default();
        match self {
            PartRuleKind::CapsPerRailPin { rail_glob, min_count, value, max_mm } => {
                let v = value.as_deref().map(|v| format!(" {v}")).unwrap_or_default();
                format!("{min_count} ×{v} cap per {rail_glob} pin{}", within(max_mm))
            }
            PartRuleKind::BulkCap { rail_glob, min_uf, max_mm } => {
                format!("a bulk cap of {min_uf} µF or more on {rail_glob}{}", within(max_mm))
            }
            PartRuleKind::StrapPin { pad, level, via } => match via {
                Some(r) => format!("pin {pad} pulled {} through {r}", level.word()),
                None => format!("pin {pad} {}", if *level == StrapLevel::Float { "left floating" } else { level.word() }),
            },
            PartRuleKind::RailVoltage { rail_glob, min_v, max_v } => format!("{rail_glob} between {min_v} V and {max_v} V"),
        }
    }
}

// ----- values ---------------------------------------------------------------

/// A value with an SI prefix: `100n`, `100nF`, `0.1uF`, `0.1 µF`, `4u7`,
/// `4.7µ`, `10k`, `4k7`, `1M`, `22R`, `100 nF 16V X7R`. The first number in
/// the text, in base units. `unit` is the unit letter to skip (`F`, `R`).
pub fn parse_si(text: &str, unit: char) -> Option<f64> {
    let t = text.trim().replace(['µ', 'μ'], "u");
    let chars: Vec<char> = t.chars().collect();
    let start = chars.iter().position(|c| c.is_ascii_digit() || *c == '.')?;
    let mut i = start;
    let mut num = String::new();
    while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
        num.push(chars[i]);
        i += 1;
    }
    while i < chars.len() && chars[i] == ' ' {
        i += 1;
    }
    let scale = |c: char| match c {
        'p' => Some(1e-12),
        'n' => Some(1e-9),
        'u' => Some(1e-6),
        'm' => Some(1e-3),
        'k' | 'K' => Some(1e3),
        'M' => Some(1e6),
        'G' => Some(1e9),
        _ => None,
    };
    let mut mult = 1.0;
    if let Some(&c) = chars.get(i) {
        if let Some(s) = scale(c) {
            mult = s;
            i += 1;
            // `4u7`, `4k7`: the prefix is the decimal point.
            let mut frac = String::new();
            while i < chars.len() && chars[i].is_ascii_digit() {
                frac.push(chars[i]);
                i += 1;
            }
            if !frac.is_empty() && !num.contains('.') {
                num = format!("{num}.{frac}");
            }
        } else if c.eq_ignore_ascii_case(&unit) || (unit == 'R' && c == 'Ω') {
            // `22R`: no prefix; `4R7`.
            i += 1;
            let mut frac = String::new();
            while i < chars.len() && chars[i].is_ascii_digit() {
                frac.push(chars[i]);
                i += 1;
            }
            if !frac.is_empty() && !num.contains('.') {
                num = format!("{num}.{frac}");
            }
        }
    }
    num.parse::<f64>().ok().map(|v| v * mult)
}

/// A capacitance in farads.
pub fn parse_capacitance(text: &str) -> Option<f64> {
    parse_si(text, 'F')
}

/// A resistance in ohms.
pub fn parse_resistance(text: &str) -> Option<f64> {
    parse_si(text, 'R')
}

/// Every value of `10n/22n`, `10n or 22n`, `10n, 22n`.
fn alternatives(text: &str) -> Vec<f64> {
    text.replace(" or ", "/").split(['/', ',', '|']).filter_map(parse_capacitance).collect()
}

/// Whether two values agree within 20%.
fn same_value(a: f64, b: f64) -> bool {
    a > 0.0 && b > 0.0 && (a / b - 1.0).abs() <= 0.2
}

/// A rail's voltage from its net name: `+3V3` 3.3, `+5V` 5, `1V1` 1.1,
/// `VCC_3.3V` 3.3, `+12V` 12. `None` when the name has no voltage.
pub fn rail_voltage(net: &str) -> Option<f64> {
    let leaf = net.rsplit('/').next().unwrap_or(net).to_ascii_uppercase();
    let c: Vec<char> = leaf.chars().collect();
    let mut i = 0;
    while i < c.len() {
        if c[i].is_ascii_digit() && (i == 0 || !c[i - 1].is_ascii_alphanumeric() || c[i - 1] == 'V') {
            let mut j = i;
            let mut whole = String::new();
            while j < c.len() && (c[j].is_ascii_digit() || c[j] == '.') {
                whole.push(c[j]);
                j += 1;
            }
            if j < c.len() && c[j] == 'V' {
                let mut frac = String::new();
                let mut k = j + 1;
                while k < c.len() && c[k].is_ascii_digit() {
                    frac.push(c[k]);
                    k += 1;
                }
                let text = if frac.is_empty() || whole.contains('.') { whole } else { format!("{whole}.{frac}") };
                if let Ok(v) = text.parse::<f64>() {
                    return Some(v);
                }
            }
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }
    None
}

// ----- names ----------------------------------------------------------------

/// `*` and `?` glob, case aside, over the whole text.
pub fn glob_match(glob: &str, text: &str) -> bool {
    let g: Vec<char> = glob.trim().to_ascii_uppercase().chars().collect();
    let t: Vec<char> = text.to_ascii_uppercase().chars().collect();
    let (mut gi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while ti < t.len() {
        if gi < g.len() && (g[gi] == '?' || g[gi] == t[ti]) {
            gi += 1;
            ti += 1;
        } else if gi < g.len() && g[gi] == '*' {
            star = Some(gi);
            mark = ti;
            gi += 1;
        } else if let Some(s) = star {
            gi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while gi < g.len() && g[gi] == '*' {
        gi += 1;
    }
    gi == g.len()
}

/// A pad's pin name, without the `_<pad number>` KiCad adds to repeated
/// names (`IOVDD_15` on pad 15 is `IOVDD`).
pub fn pin_name(p: &Pad) -> &str {
    let f = p.pin_function.trim();
    f.strip_suffix(&format!("_{}", p.pad_number)).unwrap_or(f)
}

/// Whether a pad is on the rail a glob names: its pin name, or its net's
/// name in full or after the last `/`.
pub fn pad_on_rail(board: &BoardSnapshot, p: &Pad, glob: &str) -> bool {
    if p.net_id == 0 || glob.trim().is_empty() {
        return false;
    }
    let net = board.net_name(p.net_id).unwrap_or_default();
    if is_ground_net_name(net) {
        return false;
    }
    let leaf = net.rsplit('/').next().unwrap_or(net);
    (!pin_name(p).is_empty() && glob_match(glob, pin_name(p))) || glob_match(glob, net) || glob_match(glob, leaf)
}

/// The part's pads on the rail a glob names: those whose pin name it
/// matches, or when no pin name does, those whose net it names. A rule
/// for `DVDD` pins leaves out another pin on the DVDD net (VREG_FB).
pub fn rail_pads<'a>(board: &BoardSnapshot, fp: &'a Footprint, glob: &str) -> Vec<&'a Pad> {
    let on: Vec<&Pad> = fp.pads.iter().filter(|p| pad_on_rail(board, p, glob)).collect();
    let by_pin: Vec<&Pad> = on.iter().copied().filter(|p| !pin_name(p).is_empty() && glob_match(glob, pin_name(p))).collect();
    if by_pin.is_empty() {
        on
    } else {
        by_pin
    }
}

/// A pad found by its number, or else by its pin name.
fn find_pad<'a>(fp: &'a Footprint, key: &str) -> Option<&'a Pad> {
    let k = key.trim();
    fp.pads
        .iter()
        .find(|p| p.pad_number.eq_ignore_ascii_case(k))
        .or_else(|| fp.pads.iter().find(|p| !pin_name(p).is_empty() && pin_name(p).eq_ignore_ascii_case(k)))
}

// ----- the check ------------------------------------------------------------

/// A confirmed rule a part misses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PartRuleMiss {
    pub reference: String,
    /// The pad the miss is at (a rail pin, the strap pin), if any.
    pub pad: Option<String>,
    /// The table's key and the rule's index in it.
    pub table: String,
    pub rule: usize,
    /// `U201.7 (+3V3): 0 of 1 caps per VCC pin within 5 mm (p. 9)`.
    pub text: String,
    /// The nearest qualifying distance found, or 0.
    pub gap_mm: f64,
    pub required_mm: f64,
}

/// Every two-pad capacitor (`C<digit>` reference) with one pad on ground,
/// and its other pad: decoupling caps on rails, and caps on signal pins
/// (NRST's 100 nF), which Section 13 doesn't count as decoupling.
fn ground_caps(board: &BoardSnapshot) -> Vec<(&Footprint, &Pad)> {
    let ground = |n: NetId| n != 0 && board.net_name(n).is_some_and(is_ground_net_name);
    board
        .footprints
        .values()
        .filter(|f| f.pads.len() == 2 && f.reference.starts_with('C') && f.reference[1..].starts_with(|c: char| c.is_ascii_digit()))
        .filter_map(|f| match (ground(f.pads[0].net_id), ground(f.pads[1].net_id)) {
            (true, false) if f.pads[1].net_id != 0 => Some((f, &f.pads[1])),
            (false, true) if f.pads[0].net_id != 0 => Some((f, &f.pads[0])),
            _ => None,
        })
        .collect()
}

/// The tables that apply to `fp`.
pub fn tables_for<'a>(tables: &'a [PartRules], fp: &'a Footprint) -> impl Iterator<Item = &'a PartRules> + 'a {
    tables.iter().filter(move |t| t.applies_to(fp))
}

/// Check every confirmed rule of every table against the board.
pub fn check_part_rules(board: &BoardSnapshot, tables: &[PartRules], cfg: &DecouplingConfig) -> Vec<PartRuleMiss> {
    if !tables.iter().any(|t| t.rules.iter().any(|r| r.confirmed)) {
        return Vec::new();
    }
    let caps: Vec<(&Footprint, &Pad, Option<f64>)> =
        ground_caps(board).into_iter().map(|(f, p)| (f, p, parse_capacitance(&f.value))).collect();
    let mut out = Vec::new();
    for fp in board.footprints.values() {
        for t in tables_for(tables, fp) {
            let fp = with_pin_names(fp, t.pins.as_ref());
            let fp = fp.as_ref();
            for (i, r) in t.rules.iter().enumerate().filter(|(_, r)| r.confirmed) {
                let page = if r.page > 0 { format!(" (p. {})", r.page) } else { String::new() };
                let mut miss = |pad: Option<&Pad>, what: String, gap_mm: f64, required_mm: f64| {
                    let at = match pad {
                        Some(p) => {
                            let net = board.net_name(p.net_id).filter(|_| p.net_id != 0).map(|n| format!(" ({n})")).unwrap_or_default();
                            format!("{}.{}{net}", fp.reference, p.pad_number)
                        }
                        None => fp.reference.clone(),
                    };
                    out.push(PartRuleMiss {
                        reference: fp.reference.clone(),
                        pad: pad.map(|p| p.pad_number.clone()),
                        table: t.reference_or_value.clone(),
                        rule: i,
                        text: format!("{at}: {what}{page}"),
                        gap_mm,
                        required_mm,
                    });
                };
                match &r.kind {
                    PartRuleKind::CapsPerRailPin { rail_glob, min_count, value, max_mm } => {
                        let max = max_mm.unwrap_or(cfg.decap_max_mm);
                        let want = value.as_deref().map(alternatives).unwrap_or_default();
                        let fits = |c: Option<f64>| want.is_empty() || c.is_some_and(|c| want.iter().any(|w| same_value(c, *w)));
                        let pins = rail_pads(board, fp, rail_glob);
                        // Each cap serves one pin: nearest pairs first.
                        let mut pairs: Vec<(usize, &str, f64)> = Vec::new();
                        for (pi, p) in pins.iter().enumerate() {
                            for (c, cp, v) in &caps {
                                if cp.net_id == p.net_id && fits(*v) {
                                    pairs.push((pi, c.reference.as_str(), dist(cp.position, p.position)));
                                }
                            }
                        }
                        pairs.sort_by(|a, b| a.2.total_cmp(&b.2));
                        let nearest: BTreeMap<usize, f64> = pairs.iter().fold(BTreeMap::new(), |mut m, (pi, _, d)| {
                            m.entry(*pi).or_insert(*d);
                            m
                        });
                        let mut used: BTreeSet<&str> = BTreeSet::new();
                        let mut count = vec![0u32; pins.len()];
                        for (pi, c, d) in &pairs {
                            if *d <= max && count[*pi] < *min_count && !used.contains(c) {
                                used.insert(c);
                                count[*pi] += 1;
                            }
                        }
                        let v = value.as_deref().map(|v| format!(" {v}")).unwrap_or_default();
                        for (pi, p) in pins.iter().enumerate() {
                            if count[pi] < *min_count {
                                let near = nearest.get(&pi).map(|d| format!("; nearest at {d:.1} mm")).unwrap_or_default();
                                miss(
                                    Some(p),
                                    format!("{} of {min_count}{v} caps per {rail_glob} pin within {max} mm{near}", count[pi]),
                                    nearest.get(&pi).copied().unwrap_or(0.0),
                                    max,
                                );
                            }
                        }
                    }
                    PartRuleKind::BulkCap { rail_glob, min_uf, max_mm } => {
                        let max = max_mm.unwrap_or(cfg.companion_max_mm);
                        let mut nets: BTreeMap<NetId, Vec<&Pad>> = BTreeMap::new();
                        for p in rail_pads(board, fp, rail_glob) {
                            nets.entry(p.net_id).or_default().push(p);
                        }
                        for pins in nets.values() {
                            let best = caps
                                .iter()
                                .filter(|(_, cp, v)| cp.net_id == pins[0].net_id && v.is_some_and(|v| v >= min_uf * 1e-6 * 0.8))
                                .flat_map(|(_, cp, _)| pins.iter().map(move |p| dist(cp.position, p.position)))
                                .min_by(f64::total_cmp);
                            if best.is_none_or(|d| d > max) {
                                let near = best.map(|d| format!("; nearest at {d:.1} mm")).unwrap_or_default();
                                miss(Some(pins[0]), format!("no {min_uf} µF bulk cap on {rail_glob} within {max} mm{near}"), best.unwrap_or(0.0), max);
                            }
                        }
                    }
                    PartRuleKind::StrapPin { pad, level, via } => {
                        let Some(p) = find_pad(fp, pad) else {
                            miss(None, format!("no pin {pad} for the strap rule"), 0.0, 0.0);
                            continue;
                        };
                        if let Some(why) = strap_problem(board, p, *level, via.as_deref()) {
                            miss(Some(p), why, 0.0, 0.0);
                        }
                    }
                    PartRuleKind::RailVoltage { rail_glob, min_v, max_v } => {
                        let mut seen: BTreeSet<NetId> = BTreeSet::new();
                        for p in rail_pads(board, fp, rail_glob) {
                            if !seen.insert(p.net_id) {
                                continue;
                            }
                            let Some(v) = board.net_name(p.net_id).and_then(rail_voltage) else { continue };
                            if v < *min_v - 1e-9 || v > *max_v + 1e-9 {
                                miss(Some(p), format!("{rail_glob} is {v} V, outside {min_v}–{max_v} V"), v, *max_v);
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

/// How a pin is strapped: tied to a level, pulled through a resistor, or
/// neither.
#[derive(Debug, Clone, PartialEq)]
enum Strap {
    Float,
    Tied(StrapLevel),
    Pulled(StrapLevel, String, String),
    Driven,
}

/// Why a strap pin misses its rule, or `None`.
fn strap_problem(board: &BoardSnapshot, p: &Pad, level: StrapLevel, via: Option<&str>) -> Option<String> {
    let found = strap_of(board, p);
    let says = |s: &Strap| match s {
        Strap::Float => "left floating".to_string(),
        Strap::Tied(l) => format!("tied {}", l.word()),
        Strap::Pulled(l, r, v) => format!("pulled {} through {r} ({v})", l.word()),
        Strap::Driven => "connected with no pull resistor".to_string(),
    };
    let want = match via {
        Some(r) => format!("pulled {} through {r}", level.word()),
        None if level == StrapLevel::Float => "left floating".to_string(),
        None => level.word().to_string(),
    };
    let ok = match (&found, level) {
        (Strap::Float, StrapLevel::Float) => true,
        (Strap::Tied(l), _) => *l == level && via.is_none(),
        (Strap::Pulled(l, _, v), _) => {
            *l == level
                && via.is_none_or(|w| match (parse_resistance(w), parse_resistance(v)) {
                    (Some(a), Some(b)) => (a / b - 1.0).abs() <= 0.05,
                    _ => w.eq_ignore_ascii_case(v),
                })
        }
        _ => false,
    };
    (!ok).then(|| format!("should be {want}, is {}", says(&found)))
}

fn net_level(board: &BoardSnapshot, rails: &BTreeSet<NetId>, n: NetId) -> Option<StrapLevel> {
    let name = board.net_name(n)?;
    if is_ground_net_name(name) {
        Some(StrapLevel::Low)
    } else if rails.contains(&n) || is_power_net_name(name) {
        Some(StrapLevel::High)
    } else {
        None
    }
}

fn strap_of(board: &BoardSnapshot, p: &Pad) -> Strap {
    if p.net_id == 0 || board.pads().filter(|q| q.net_id == p.net_id).count() <= 1 {
        return Strap::Float;
    }
    let rails = rail_nets(board);
    if let Some(l) = net_level(board, &rails, p.net_id) {
        return Strap::Tied(l);
    }
    let resistor = |r: &str| {
        let mut c = r.chars();
        c.next() == Some('R') && c.next().is_some_and(|d| d.is_ascii_digit())
    };
    for f in board.footprints.values().filter(|f| f.pads.len() == 2 && resistor(&f.reference) && f.reference != p.footprint_ref) {
        let (a, b) = (&f.pads[0], &f.pads[1]);
        let other = if a.net_id == p.net_id { b.net_id } else if b.net_id == p.net_id { a.net_id } else { continue };
        if let Some(l) = net_level(board, &rails, other) {
            return Strap::Pulled(l, f.reference.clone(), f.value.clone());
        }
    }
    Strap::Driven
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{LayerId, PadShape};

    fn pad(r: &str, n: &str, f: &str, net: NetId, at: [f64; 2]) -> Pad {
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
            pin_function: f.into(),
        }
    }

    fn fp(r: &str, value: &str, pads: Vec<Pad>) -> Footprint {
        Footprint {
            reference: r.into(),
            kicad_uuid: None,
            value: value.into(),
            position: [0.0, 0.0],
            rotation_deg: 0.0,
            layer: LayerId::FCu,
            pads,
            graphics: vec![],
            locked: false,
            group: None,
        }
    }

    const GND: NetId = 1;
    const V33: NetId = 2;
    const BOOT: NetId = 3;
    const SIG: NetId = 4;

    fn board() -> BoardSnapshot {
        let mut b = BoardSnapshot::default();
        for (id, n) in [(GND, "GND"), (V33, "+3V3"), (BOOT, "/BOOT"), (SIG, "/D0")] {
            b.nets.insert(id, n.into());
        }
        let parts = vec![
            fp(
                "U1",
                "74LVC16373A",
                vec![
                    pad("U1", "7", "VCC_7", V33, [0.0, 0.0]),
                    pad("U1", "18", "VCC_18", V33, [0.0, 20.0]),
                    pad("U1", "4", "GND_4", GND, [0.0, 2.0]),
                    pad("U1", "9", "BOOT", BOOT, [0.0, 4.0]),
                    pad("U1", "10", "D0", SIG, [0.0, 6.0]),
                    // On the rail's net, but not a VCC pin.
                    pad("U1", "11", "VREF", V33, [0.0, 40.0]),
                ],
            ),
            fp("C1", "100n", vec![pad("C1", "1", "", V33, [1.0, 0.0]), pad("C1", "2", "", GND, [2.0, 0.0])]),
            fp("C2", "10u", vec![pad("C2", "1", "", V33, [3.0, 0.0]), pad("C2", "2", "", GND, [4.0, 0.0])]),
            fp("R1", "10k", vec![pad("R1", "1", "", BOOT, [1.0, 4.0]), pad("R1", "2", "", V33, [2.0, 4.0])]),
            fp("U2", "MCU", vec![pad("U2", "1", "", SIG, [9.0, 6.0]), pad("U2", "2", "", GND, [9.0, 8.0]), pad("U2", "3", "", V33, [9.0, 9.0])]),
        ];
        for f in parts {
            b.footprints.insert(f.reference.clone(), f);
        }
        b
    }

    fn table(kind: PartRuleKind, confirmed: bool) -> PartRules {
        PartRules {
            reference_or_value: "74LVC16373".into(),
            rules: vec![PartRule { kind, quote: "q".into(), page: 9, confirmed }],
            source: None,
            pins: None,
        }
    }

    fn caps(value: Option<&str>) -> PartRuleKind {
        PartRuleKind::CapsPerRailPin { rail_glob: "VCC".into(), min_count: 1, value: value.map(Into::into), max_mm: None }
    }

    #[test]
    fn values_and_voltages_parse() {
        for (t, v) in [("100n", 100e-9), ("100nF", 100e-9), ("0.1uF", 100e-9), ("0.1 µF", 100e-9), ("4u7", 4.7e-6), ("100nF 16V X7R", 100e-9), ("22p", 22e-12)] {
            assert!((parse_capacitance(t).unwrap() - v).abs() < v * 1e-9, "{t}");
        }
        for (t, v) in [("10k", 1e4), ("4k7", 4700.0), ("22R", 22.0), ("4R7", 4.7), ("1M", 1e6), ("330", 330.0)] {
            assert!((parse_resistance(t).unwrap() - v).abs() < 1e-6, "{t}");
        }
        for (n, v) in [("+3V3", Some(3.3)), ("+5V", Some(5.0)), ("/Power/1V1", Some(1.1)), ("VCC_3.3V", Some(3.3)), ("+12V", Some(12.0)), ("GND", None), ("/D0", None), ("VREG_VIN", None)] {
            assert_eq!(rail_voltage(n), v, "{n}");
        }
        assert!(glob_match("*IOVDD", "QSPI_IOVDD") && glob_match("vcc", "VCC") && glob_match("V?D", "VDD") && !glob_match("VDD", "DVDD"));
        let b = board();
        let u1 = &b.footprints["U1"];
        let pads = |g: &str| rail_pads(&b, u1, g).iter().map(|p| p.pad_number.clone()).collect::<Vec<_>>();
        assert_eq!(pads("VCC"), vec!["7", "18"], "pins named VCC only, not VREF on the same net");
        assert_eq!(pads("+3V3"), vec!["7", "18", "11"], "by net when no pin is named so");
    }

    #[test]
    fn unconfirmed_rules_are_not_checked() {
        let b = board();
        assert!(check_part_rules(&b, &[table(caps(None), false)], &DecouplingConfig::default()).is_empty());
    }

    #[test]
    fn caps_per_rail_pin_counts_each_cap_once() {
        let b = board();
        let cfg = DecouplingConfig::default();
        // Pin 7 has C1 (and C2) close; pin 18 is 20 mm away from both.
        let m = check_part_rules(&b, &[table(caps(None), true)], &cfg);
        assert_eq!(m.len(), 1, "{m:?}");
        assert_eq!(m[0].pad.as_deref(), Some("18"));
        assert!(m[0].text.starts_with("U1.18 (+3V3): 0 of 1 caps per VCC pin within 5 mm"), "{}", m[0].text);
        assert!(m[0].text.ends_with("(p. 9)"));
        // Two per pin: C1 and C2 both serve pin 7.
        let two = PartRuleKind::CapsPerRailPin { rail_glob: "VCC".into(), min_count: 2, value: None, max_mm: None };
        assert_eq!(check_part_rules(&b, &[table(two, true)], &cfg).len(), 1);
        // Only 10n caps count: none here.
        assert_eq!(check_part_rules(&b, &[table(caps(Some("10n/22n")), true)], &cfg).len(), 2);
        assert_eq!(check_part_rules(&b, &[table(caps(Some("0.1uF")), true)], &cfg).len(), 1);
    }

    #[test]
    fn bulk_strap_and_voltage_rules() {
        let b = board();
        let cfg = DecouplingConfig::default();
        let run = |k: PartRuleKind| check_part_rules(&b, &[table(k, true)], &cfg);
        assert!(run(PartRuleKind::BulkCap { rail_glob: "VCC".into(), min_uf: 10.0, max_mm: None }).is_empty());
        assert_eq!(run(PartRuleKind::BulkCap { rail_glob: "VCC".into(), min_uf: 47.0, max_mm: None }).len(), 1);
        assert!(run(PartRuleKind::StrapPin { pad: "BOOT".into(), level: StrapLevel::High, via: Some("10k".into()) }).is_empty());
        assert!(run(PartRuleKind::StrapPin { pad: "9".into(), level: StrapLevel::High, via: None }).is_empty());
        let low = run(PartRuleKind::StrapPin { pad: "9".into(), level: StrapLevel::Low, via: None });
        assert_eq!(low.len(), 1);
        assert!(low[0].text.contains("should be low, is pulled high through R1 (10k)"), "{}", low[0].text);
        assert_eq!(run(PartRuleKind::StrapPin { pad: "9".into(), level: StrapLevel::High, via: Some("4k7".into()) }).len(), 1);
        assert_eq!(run(PartRuleKind::StrapPin { pad: "10".into(), level: StrapLevel::Float, via: None }).len(), 1);
        assert!(run(PartRuleKind::RailVoltage { rail_glob: "VCC".into(), min_v: 1.65, max_v: 3.6 }).is_empty());
        let v = run(PartRuleKind::RailVoltage { rail_glob: "VCC".into(), min_v: 1.0, max_v: 1.3 });
        assert_eq!(v.len(), 1, "one miss per rail, not per pin");
    }

    #[test]
    fn tables_match_by_reference_or_value_and_the_sidecar_round_trips() {
        let b = board();
        let u1 = &b.footprints["U1"];
        assert!(table(caps(None), true).applies_to(u1));
        let by_ref = PartRules { reference_or_value: "u1".into(), rules: vec![], source: None, pins: None };
        assert!(by_ref.applies_to(u1) && !by_ref.applies_to(&b.footprints["U2"]));
        let s = Sidecar { part_rules: vec![table(caps(Some("100n")), true)], ..Default::default() };
        let text = serde_json::to_string_pretty(&s).unwrap();
        assert_eq!(serde_json::from_str::<Sidecar>(&text).unwrap(), s);
        assert_eq!(serde_json::from_str::<Sidecar>("{}").unwrap(), Sidecar::default());
        assert_eq!(sidecar_name("A500-ARClone.kicad_pcb"), "A500-ARClone.pcblive.json");
        // A pin map round-trips; a table without one reads as before.
        let mut t = table(caps(None), true);
        t.pins = Some(PinMap { from: "p. 28".into(), names: [("3".to_string(), "VDD".to_string())].into() });
        let s = Sidecar { part_rules: vec![t], ..Default::default() };
        assert_eq!(serde_json::from_str::<Sidecar>(&serde_json::to_string(&s).unwrap()).unwrap(), s);
    }

    #[test]
    fn a_pin_map_names_pads_the_board_leaves_unnamed() {
        let b = board();
        let cfg = DecouplingConfig::default();
        // U2's pads have no pin names: a VDD rule finds no pin.
        let rule = PartRule { kind: PartRuleKind::CapsPerRailPin { rail_glob: "VDD".into(), min_count: 1, value: None, max_mm: None }, quote: String::new(), page: 42, confirmed: true };
        let mut t = PartRules { reference_or_value: "U2".into(), rules: vec![rule], source: None, pins: None };
        assert!(check_part_rules(&b, std::slice::from_ref(&t), &cfg).is_empty());
        // The datasheet's pinout names pad 3 VDD: its missing cap is found.
        t.pins = Some(PinMap { from: "the pinout table, p. 3".into(), names: [("3".to_string(), "VDD".to_string()), ("2".to_string(), "VSS".to_string())].into() });
        let miss = check_part_rules(&b, std::slice::from_ref(&t), &cfg);
        assert_eq!(miss.iter().map(|m| m.pad.as_deref()).collect::<Vec<_>>(), vec![Some("3")], "{miss:?}");
        // A name the board gives wins over the pinout's: U1's pad 11 is VREF.
        let other = PinMap { from: String::new(), names: [("11".to_string(), "VDD".to_string())].into() };
        assert!(matches!(with_pin_names(&b.footprints["U1"], Some(&other)), Cow::Borrowed(_)));
        let u2 = with_pin_names(&b.footprints["U2"], t.pins.as_ref());
        assert_eq!(u2.pads.iter().map(|p| p.pin_function.as_str()).collect::<Vec<_>>(), vec!["", "VSS", "VDD"]);
    }
}
