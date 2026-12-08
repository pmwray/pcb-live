//! Read-only board queries for Ask the board (SPEC 14.8).
//!
//! The model asks for a query by type and gives the names it took from
//! the question ([`QueryCall`]). Code resolves every name against the
//! board, runs the query and returns JSON for the model to word. A name
//! that is not on the board is an error naming the closest matches, never
//! a guess. Results are capped so they fit a small model's context.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{item_facts, layer_name, AirwireBlockers, AssistContext};
use crate::geometry::dist;
use crate::model::{is_power_net_name, BoardSnapshot, LayerId, NetId, COPPER_LAYERS};
use crate::placement::{overlapping_pairs, DecouplingConfig, ScoreIndex};
use crate::ratsnest::Airwire;
use crate::rules::{DrcKind, DrcMarker, NetClass};

/// Most items of one kind in a result; the rest are counted.
pub const LIST_MAX: usize = 20;

/// Most airwires whose blockers `unrouted` looks up for one net.
pub const BLOCKERS_MAX: usize = 3;

/// Most query calls for one question (14.8).
pub const CALLS_MAX: usize = 4;

/// Most names in one call.
pub const NAMES_MAX: usize = 3;

/// The query types, with what each is for and what its names are. The
/// model picks by name; the text goes in its prompt.
pub const QUERIES: [(&str, &str); 11] = [
    ("find", "parts and nets whose name or value contains a text; names: the text"),
    ("net_info", "one net: its class, pads, parts, routed length, vias, layers and what is unrouted; names: the net"),
    ("part_info", "one part: its value, side, position, pads and their nets, unrouted nets and decoupling issues; names: the part reference"),
    ("unrouted", "what is still unrouted, and what blocks it; names: a net or a part, or none for the whole board"),
    ("lengths", "routed track lengths, vias and unrouted length per net; names: nets or a pattern such as /D*, or none for the longest"),
    ("layer_usage", "track length, nets and zones per copper layer; names: a layer such as F.Cu, or none for all"),
    ("drc_markers", "design rule check markers; names: a kind (clearance, edge, unconnected, decoupling), a net or a part, or none for all"),
    ("decoupling", "decoupling problems: power pins without a nearby cap, caps far from their pin; names: a part, or none for all"),
    ("part_rule_misses", "missed rules from datasheet part tables; names: a part, or none for all"),
    ("placement_score", "the placement score: total airwire length and crossings, and overlapping parts; names: none"),
    ("overlaps", "parts whose courtyards overlap; names: a part, or none for all"),
];

/// One query the model asked for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryCall {
    pub query: String,
    #[serde(default)]
    pub names: Vec<String>,
}

/// A call and what it returned: the result, or the error the model sees.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryOutcome {
    pub call: QueryCall,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// What the queries read besides the board.
pub struct QueryInput<'a> {
    pub board: &'a BoardSnapshot,
    pub ctx: &'a AssistContext,
    pub ratsnest: &'a BTreeMap<NetId, Vec<Airwire>>,
    pub drc: &'a [DrcMarker],
    pub decoupling: &'a DecouplingConfig,
    /// Part requirement tables (14.8a); their misses are in `drc`.
    pub part_rules: &'a [crate::part_rules::PartRules],
    /// The router's blocker report (pcb-core can't call the router).
    pub blockers: Option<&'a BlockersFn<'a>>,
}

/// The router's blocker report for one airwire: net, from, to.
pub type BlockersFn<'a> = dyn Fn(NetId, [f64; 2], [f64; 2]) -> AirwireBlockers + 'a;

/// Run one call. `Err` is the message the model is shown.
pub fn run(q: &QueryInput, call: &QueryCall) -> Result<Value, String> {
    // "none", "all" and query names are a small model's way of giving no
    // name; they name nothing on a board.
    let placeholder = |n: &str| {
        ["none", "all", "any", "null", "n/a", "board", "the board"].contains(&n.to_lowercase().as_str())
            || QUERIES.iter().any(|(t, _)| t.eq_ignore_ascii_case(n))
    };
    let names: Vec<&str> = call.names.iter().map(|n| n.trim()).filter(|n| !n.is_empty() && !placeholder(n)).collect();
    if names.len() > NAMES_MAX {
        return Err(format!("at most {NAMES_MAX} names per query"));
    }
    let b = q.board;
    match call.query.as_str() {
        "find" => {
            let text = names.first().ok_or("find needs the text to look for")?;
            Ok(find(b, text))
        }
        // A part given for a net, or a net for a part, is answered as what
        // it is: the name is on the board, so nothing is guessed.
        "net_info" | "part_info" => {
            let n = names.first().ok_or_else(|| format!("{} needs a {} name", call.query, if call.query == "net_info" { "net" } else { "part" }))?;
            match part_or_net(b, n)? {
                Target::Part(r) => Ok(part_info(q, &r)),
                Target::Net(net) => Ok(net_info(q, net)),
            }
        }
        "unrouted" => match names.first() {
            None => Ok(unrouted_board(q)),
            Some(n) => match part_or_net(b, n)? {
                Target::Part(r) => Ok(unrouted_part(q, &r)),
                Target::Net(net) => Ok(unrouted_net(q, net)),
            },
        },
        "lengths" => lengths(q, &names),
        "layer_usage" => {
            let layer = names.first().map(|l| resolve_layer(l)).transpose()?;
            Ok(layer_usage(b, layer))
        }
        "drc_markers" => drc_markers(q, names.first().copied()),
        "decoupling" => {
            let part = names.first().map(|r| resolve_part(b, r)).transpose()?;
            Ok(decoupling(q, part.as_deref()))
        }
        "part_rule_misses" => {
            let part = names.first().map(|r| resolve_part(b, r)).transpose()?;
            Ok(part_rule_misses(q, part.as_deref()))
        }
        "placement_score" => {
            let s = ScoreIndex::build(b).score;
            Ok(json!({ "airwire_mm": round(s.wire_mm), "crossings": s.crossings, "overlapping_pairs": overlapping_pairs(b).len() }))
        }
        "overlaps" => {
            let part = names.first().map(|r| resolve_part(b, r)).transpose()?;
            let pairs: Vec<String> = overlapping_pairs(b)
                .into_iter()
                .filter(|(x, y)| part.as_ref().is_none_or(|p| x == p || y == p))
                .map(|(x, y)| format!("{x} and {y}"))
                .collect();
            Ok(capped("overlapping", pairs))
        }
        other => Err(format!("no query named {other}; the queries are {}", QUERIES.map(|(n, _)| n).join(", "))),
    }
}

/// Run each call; at most [`CALLS_MAX`] are run, the rest are dropped.
pub fn run_all(q: &QueryInput, calls: &[QueryCall]) -> Vec<QueryOutcome> {
    calls
        .iter()
        .take(CALLS_MAX)
        .map(|c| match run(q, c) {
            Ok(v) => QueryOutcome { call: c.clone(), result: Some(v), error: None },
            Err(e) => QueryOutcome { call: c.clone(), result: None, error: Some(e) },
        })
        .collect()
}

// ----- names ----------------------------------------------------------------

/// The last part of a hierarchical net name: `/Core and Bus/E` → `E`.
fn leaf(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            cur.push((prev[j] + usize::from(ca != cb)).min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Up to five candidates closest to `name`: those containing it (or
/// contained in it) first, then by edit distance on the leaf.
pub fn closest<'a>(name: &str, candidates: impl Iterator<Item = &'a str>) -> Vec<String> {
    let n = name.to_lowercase();
    let mut scored: Vec<(usize, usize, &str)> = candidates
        .map(|c| {
            let l = c.to_lowercase();
            let lf = leaf(&l);
            let contains = !n.is_empty() && (l.contains(&n) || (lf.len() > 1 && n.contains(lf)));
            (usize::from(!contains), edit_distance(&n, lf).min(edit_distance(&n, &l)), c)
        })
        .collect();
    scored.sort();
    scored.into_iter().filter(|(c, d, _)| *c == 0 || *d <= 3.max(n.len() / 2)).take(5).map(|(_, _, c)| c.to_string()).collect()
}

fn not_found(what: &str, name: &str, near: Vec<String>) -> String {
    if near.is_empty() {
        format!("no {what} named {name} on the board")
    } else {
        format!("no {what} named {name} on the board; the closest are {}", near.join(", "))
    }
}

/// A net by its full name, case aside, or by its leaf (`VUSB` for
/// `/Power and USB-C/VUSB`) when only one net has that leaf.
pub fn resolve_net(b: &BoardSnapshot, name: &str) -> Result<NetId, String> {
    let named = || b.nets.iter().filter(|(id, _)| **id != 0);
    if let Some(id) = b.net_id(name).filter(|id| *id != 0) {
        return Ok(id);
    }
    let n = name.trim_start_matches('/').to_lowercase();
    let exact: Vec<NetId> = named().filter(|(_, s)| s.trim_start_matches('/').to_lowercase() == n).map(|(id, _)| *id).collect();
    if let [id] = exact[..] {
        return Ok(id);
    }
    let leaves: Vec<NetId> = named().filter(|(_, s)| leaf(s).to_lowercase() == leaf(&n)).map(|(id, _)| *id).collect();
    match leaves[..] {
        [id] => Ok(id),
        [] => Err(not_found("net", name, closest(name, named().map(|(_, s)| s.as_str())))),
        _ => Err(format!(
            "{name} matches more than one net: {}",
            leaves.iter().filter_map(|id| b.net_name(*id)).collect::<Vec<_>>().join(", ")
        )),
    }
}

/// A part by its reference, case aside.
pub fn resolve_part(b: &BoardSnapshot, name: &str) -> Result<String, String> {
    if b.footprints.contains_key(name) {
        return Ok(name.to_string());
    }
    b.footprints
        .keys()
        .find(|r| r.eq_ignore_ascii_case(name))
        .cloned()
        .ok_or_else(|| not_found("part", name, closest(name, b.footprints.keys().map(String::as_str))))
}

/// A copper layer by its KiCad name, case aside, or top/front/bottom/back.
pub fn resolve_layer(name: &str) -> Result<LayerId, String> {
    let n = name.trim().to_lowercase();
    match n.as_str() {
        "top" | "front" => return Ok(LayerId::FCu),
        "bottom" | "back" => return Ok(LayerId::BCu),
        _ => {}
    }
    let names = || COPPER_LAYERS.iter().filter_map(|l| l.kicad_name());
    COPPER_LAYERS
        .iter()
        .find(|l| l.kicad_name().is_some_and(|k| k.to_lowercase() == n || k.to_lowercase().trim_end_matches(".cu") == n))
        .copied()
        .ok_or_else(|| not_found("copper layer", name, closest(name, names())))
}

/// The one part whose value contains `name` (`ESP32` for
/// `ESP32-S3-WROOM-1-N8`), if exactly one does.
pub fn part_by_value(b: &BoardSnapshot, name: &str) -> Option<String> {
    let n = name.to_lowercase();
    if n.len() < 3 {
        return None;
    }
    let mut hits = b.footprints.values().filter(|f| f.value.to_lowercase().contains(&n));
    let first = hits.next()?;
    hits.next().is_none().then(|| first.reference.clone())
}

enum Target {
    Part(String),
    Net(NetId),
}

fn part_or_net(b: &BoardSnapshot, name: &str) -> Result<Target, String> {
    if let Ok(r) = resolve_part(b, name) {
        return Ok(Target::Part(r));
    }
    if let Some(r) = part_by_value(b, name) {
        return Ok(Target::Part(r));
    }
    resolve_net(b, name).map(Target::Net).map_err(|e| {
        let parts = closest(name, b.footprints.keys().map(String::as_str));
        let nets = closest(name, b.nets.iter().filter(|(id, _)| **id != 0).map(|(_, s)| s.as_str()));
        let near: Vec<String> = parts.into_iter().chain(nets).take(5).collect();
        if near.is_empty() {
            e.replace("no net named", "no part or net named")
        } else {
            format!("no part or net named {name} on the board; the closest are {}", near.join(", "))
        }
    })
}

// ----- results --------------------------------------------------------------

fn round(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

/// `{key: first LIST_MAX items, more: the rest's count}`.
fn capped(key: &str, items: Vec<impl Serialize>) -> Value {
    let more = items.len().saturating_sub(LIST_MAX);
    let shown: Vec<Value> = items.into_iter().take(LIST_MAX).map(|i| json!(i)).collect();
    let mut v = json!({ key: shown });
    if more > 0 {
        v["more"] = json!(more);
    }
    v
}

fn net_label(b: &BoardSnapshot, net: NetId) -> String {
    b.net_name(net).unwrap_or("?").to_string()
}

/// The pad at a point, as `ref.pad`.
fn pad_at(b: &BoardSnapshot, at: [f64; 2]) -> Option<String> {
    b.pads().find(|p| dist(p.position, at) < 1e-3).map(|p| format!("{}.{}", p.footprint_ref, p.pad_number))
}

fn find(b: &BoardSnapshot, text: &str) -> Value {
    let t = text.to_lowercase();
    let parts: Vec<String> = b
        .footprints
        .values()
        .filter(|f| f.reference.to_lowercase().contains(&t) || f.value.to_lowercase().contains(&t))
        .map(|f| format!("{} ({})", f.reference, f.value))
        .collect();
    let nets: Vec<&str> = b.nets.iter().filter(|(id, n)| **id != 0 && n.to_lowercase().contains(&t)).map(|(_, n)| n.as_str()).collect();
    let mut v = json!({ "parts": capped("found", parts)["found"], "nets": capped("found", nets.clone())["found"] });
    v["part_count"] = json!(b.footprints.values().filter(|f| f.reference.to_lowercase().contains(&t) || f.value.to_lowercase().contains(&t)).count());
    v["net_count"] = json!(nets.len());
    v
}

struct NetCopper {
    routed_mm: f64,
    segments: usize,
    vias: usize,
    layers: BTreeSet<String>,
}

fn net_copper(b: &BoardSnapshot, net: NetId) -> NetCopper {
    let segs: Vec<_> = b.segments.values().filter(|s| s.net_id == net).collect();
    NetCopper {
        routed_mm: segs.iter().map(|s| dist(s.start, s.end)).sum(),
        segments: segs.len(),
        vias: b.vias.values().filter(|v| v.net_id == net).count(),
        layers: segs.iter().map(|s| layer_name(s.layer)).collect(),
    }
}

fn unrouted_mm(q: &QueryInput, net: NetId) -> f64 {
    q.ratsnest.get(&net).map_or(0.0, |w| w.iter().map(|a| dist(a.from, a.to)).sum())
}

fn net_info(q: &QueryInput, net: NetId) -> Value {
    let b = q.board;
    let name = net_label(b, net);
    let pads: Vec<String> = b.pads().filter(|p| p.net_id == net).map(|p| format!("{}.{}", p.footprint_ref, p.pad_number)).collect();
    let parts: BTreeSet<&str> = b.pads().filter(|p| p.net_id == net).map(|p| p.footprint_ref.as_str()).collect();
    let c = net_copper(b, net);
    let airwires = q.ratsnest.get(&net).map_or(0, Vec::len);
    let mut v = json!({
        "net": name,
        "class": NetClass::find(&q.ctx.net_classes, &name).map(|c| c.name.clone()),
        "power": is_power_net_name(&name),
        "pad_count": pads.len(),
        "pads": capped("pads", pads)["pads"],
        "parts": capped("parts", parts.into_iter().collect())["parts"],
        "routed_mm": round(c.routed_mm),
        "track_segments": c.segments,
        "vias": c.vias,
        "layers": c.layers,
        "zones": b.zones.values().filter(|z| z.net_id == net && z.keepout.is_none()).map(|z| layer_name(z.layer)).collect::<Vec<_>>(),
        "unrouted_airwires": airwires,
        "unrouted_mm": round(unrouted_mm(q, net)),
    });
    if is_power_net_name(&name) && airwires == 0 {
        v["note"] = json!("Power nets are usually left to copper planes, so the ratsnest doesn't show them.");
    }
    v
}

fn part_info(q: &QueryInput, r: &str) -> Value {
    let b = q.board;
    let fp = &b.footprints[r];
    let pads: Vec<String> = fp
        .pads
        .iter()
        .map(|p| if p.net_id == 0 { format!("{} (no net)", p.pad_number) } else { format!("{} ({})", p.pad_number, net_label(b, p.net_id)) })
        .collect();
    let nets: BTreeSet<NetId> = fp.pads.iter().map(|p| p.net_id).filter(|n| *n != 0).collect();
    let unrouted: Vec<String> = nets.iter().filter(|n| q.ratsnest.get(n).is_some_and(|w| !w.is_empty())).map(|n| net_label(b, *n)).collect();
    let issues: Vec<String> = crate::placement::decoupling_report(b, q.decoupling)
        .iter()
        .filter(|i| issue_mentions(i, r))
        .map(|i| i.describe(b))
        .collect();
    let overlaps: Vec<String> =
        overlapping_pairs(b).into_iter().filter_map(|(x, y)| if x == r { Some(y) } else if y == r { Some(x) } else { None }).collect();
    json!({
        "part": r,
        "value": fp.value,
        "side": if fp.layer == LayerId::BCu { "bottom" } else { "top" },
        "position_mm": [round(fp.position[0]), round(fp.position[1])],
        "rotation_deg": round(fp.rotation_deg),
        "locked": fp.locked,
        "pad_count": fp.pads.len(),
        "pads": capped("pads", pads)["pads"],
        "net_count": nets.len(),
        "unrouted_nets": capped("nets", unrouted)["nets"],
        "decoupling_issues": issues,
        "overlaps": overlaps,
    })
}

fn issue_mentions(i: &crate::placement::DecouplingIssue, r: &str) -> bool {
    use crate::placement::DecouplingIssue as D;
    match i {
        D::PinWithoutCap { reference, .. } => reference == r,
        D::CapFar { cap, owner, .. } => cap == r || owner == r,
        D::CapUnowned { cap, .. } => cap == r,
    }
}

fn unrouted_board(q: &QueryInput) -> Value {
    let b = q.board;
    let mut nets: Vec<(usize, String)> =
        q.ratsnest.iter().filter(|(_, w)| !w.is_empty()).map(|(n, w)| (w.len(), net_label(b, *n))).collect();
    nets.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let total: usize = nets.iter().map(|(n, _)| n).sum();
    let mut v = capped("nets", nets.iter().map(|(n, s)| format!("{s}: {n} airwire(s)")).collect());
    v["airwires"] = json!(total);
    v["net_count"] = json!(nets.len());
    v["note"] = json!("Power nets left to planes are not counted.");
    v
}

fn airwire_entry(q: &QueryInput, w: &Airwire, with_blockers: bool) -> Value {
    let b = q.board;
    let end = |at: [f64; 2]| pad_at(b, at).unwrap_or_else(|| format!("({:.2}, {:.2})", at[0], at[1]));
    let mut v = json!({ "from": end(w.from), "to": end(w.to), "length_mm": round(dist(w.from, w.to)) });
    if let (true, Some(f)) = (with_blockers, q.blockers) {
        let r = f(w.net_id, w.from, w.to);
        let side = |e: &super::EndBlockers| {
            json!({
                "class": e.class,
                "blockers": e.blockers.iter().take(6).map(|x| x.describe()).collect::<Vec<_>>(),
                "via_fits": e.via_fits,
            })
        };
        v["from_end"] = side(&r.from);
        v["to_end"] = side(&r.to);
    }
    v
}

fn unrouted_net(q: &QueryInput, net: NetId) -> Value {
    let wires = q.ratsnest.get(&net).cloned().unwrap_or_default();
    let name = net_label(q.board, net);
    let list: Vec<Value> = wires.iter().enumerate().map(|(i, w)| airwire_entry(q, w, i < BLOCKERS_MAX)).collect();
    let mut v = capped("airwires", list);
    v["net"] = json!(name);
    v["airwire_count"] = json!(wires.len());
    if wires.is_empty() {
        v["note"] = json!(if is_power_net_name(&name) {
            "Nothing unrouted shows: power nets are left to planes, so the ratsnest doesn't show them."
        } else {
            "The net is fully routed."
        });
    }
    v
}

fn unrouted_part(q: &QueryInput, r: &str) -> Value {
    let b = q.board;
    let fp = &b.footprints[r];
    let at: Vec<[f64; 2]> = fp.pads.iter().map(|p| p.position).collect();
    let touches = |w: &Airwire| at.iter().any(|p| dist(*p, w.from) < 1e-3 || dist(*p, w.to) < 1e-3);
    let mut list = Vec::new();
    for w in q.ratsnest.values().flatten().filter(|w| touches(w)) {
        let mut e = airwire_entry(q, w, list.len() < BLOCKERS_MAX);
        e["net"] = json!(net_label(b, w.net_id));
        list.push(e);
    }
    let n = list.len();
    let mut v = capped("airwires", list);
    v["part"] = json!(r);
    v["airwire_count"] = json!(n);
    v
}

fn lengths(q: &QueryInput, names: &[&str]) -> Result<Value, String> {
    let b = q.board;
    let row = |net: NetId| {
        let c = net_copper(b, net);
        (net_label(b, net), round(c.routed_mm), c.vias, round(unrouted_mm(q, net)))
    };
    let to_json = |rows: Vec<(String, f64, usize, f64)>| -> Value {
        rows.into_iter().map(|(n, mm, v, u)| json!({ "net": n, "routed_mm": mm, "vias": v, "unrouted_mm": u })).collect::<Vec<_>>().into()
    };
    let mut nets: Vec<NetId> = Vec::new();
    for n in names {
        if n.contains(['*', '?']) {
            let class = NetClass { pattern: (*n).to_string(), ..NetClass::defaults().remove(0) };
            let matched: Vec<NetId> = b.nets.iter().filter(|(id, s)| **id != 0 && class.matches(s)).map(|(id, _)| *id).collect();
            if matched.is_empty() {
                return Err(format!("no net matches {n}"));
            }
            nets.extend(matched);
        } else {
            nets.push(resolve_net(b, n)?);
        }
    }
    if nets.is_empty() {
        let mut rows: Vec<_> = b.nets.keys().filter(|id| **id != 0).map(|id| row(*id)).filter(|r| r.1 > 0.0).collect();
        rows.sort_by(|a, b| b.1.total_cmp(&a.1));
        let total: f64 = rows.iter().map(|r| r.1).sum();
        rows.truncate(10);
        return Ok(json!({ "longest": to_json(rows), "total_routed_mm": round(total) }));
    }
    nets.dedup();
    let rows: Vec<_> = nets.iter().map(|n| row(*n)).collect();
    let routed: Vec<f64> = rows.iter().map(|r| r.1).filter(|mm| *mm > 0.0).collect();
    let n = rows.len();
    let mut v = json!({ "nets": to_json(rows.into_iter().take(LIST_MAX).collect()), "net_count": n });
    if routed.len() > 1 {
        let lo = routed.iter().copied().fold(f64::INFINITY, f64::min);
        let hi = routed.iter().copied().fold(0.0, f64::max);
        v["shortest_mm"] = json!(lo);
        v["longest_mm"] = json!(hi);
        v["skew_mm"] = json!(round(hi - lo));
    }
    Ok(v)
}

fn layer_usage(b: &BoardSnapshot, only: Option<LayerId>) -> Value {
    let layers: Vec<Value> = COPPER_LAYERS
        .iter()
        .filter(|l| only.is_none_or(|o| o == **l))
        .filter_map(|l| {
            let segs: Vec<_> = b.segments.values().filter(|s| s.layer == *l).collect();
            let zones: Vec<String> =
                b.zones.values().filter(|z| z.layer == *l && z.keepout.is_none()).map(|z| net_label(b, z.net_id)).collect();
            if segs.is_empty() && zones.is_empty() && only.is_none() {
                return None;
            }
            let nets: BTreeSet<NetId> = segs.iter().map(|s| s.net_id).collect();
            Some(json!({
                "layer": layer_name(*l),
                "track_mm": round(segs.iter().map(|s| dist(s.start, s.end)).sum()),
                "track_segments": segs.len(),
                "nets": nets.len(),
                "zones": zones,
            }))
        })
        .collect();
    json!({ "layers": layers, "vias": b.vias.len() })
}

fn drc_kind(name: &str) -> Option<DrcKind> {
    match name.to_lowercase().as_str() {
        "clearance" | "clearances" => Some(DrcKind::Clearance),
        "edge" | "edges" | "edge clearance" => Some(DrcKind::Edge),
        "unconnected" | "unconnected pads" => Some(DrcKind::Unconnected),
        "decoupling" => Some(DrcKind::Decoupling),
        "part rule" | "part_rule" | "part rules" | "partrule" => Some(DrcKind::PartRule),
        _ => None,
    }
}

fn drc_markers(q: &QueryInput, name: Option<&str>) -> Result<Value, String> {
    let b = q.board;
    let items = |m: &DrcMarker| [Some(m.a), m.b].into_iter().flatten().filter_map(|id| item_facts(b, q.ctx, id)).collect::<Vec<_>>();
    let keep: Box<dyn Fn(&DrcMarker) -> bool> = match name {
        None => Box::new(|_| true),
        Some(n) => match drc_kind(n) {
            Some(k) => Box::new(move |m| m.kind == k),
            None => match part_or_net(b, n)? {
                Target::Part(r) => Box::new(move |m| {
                    items(m).iter().any(|i| i.part.as_deref() == Some(r.as_str())) || m.detail.as_deref().is_some_and(|d| d.contains(&r))
                }),
                Target::Net(net) => {
                    let s = net_label(b, net);
                    Box::new(move |m| items(m).iter().any(|i| i.net.as_deref() == Some(s.as_str())))
                }
            },
        },
    };
    let shown: Vec<&DrcMarker> = q.drc.iter().filter(|m| keep(m)).collect();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for m in &shown {
        *counts.entry(format!("{:?}", m.kind).to_lowercase()).or_default() += 1;
    }
    let list: Vec<Value> = shown
        .iter()
        .map(|m| {
            let mut v = json!({
                "kind": format!("{:?}", m.kind).to_lowercase(),
                "items": items(m).iter().map(|i| i.describe()).collect::<Vec<_>>(),
                "at": [round(m.at[0]), round(m.at[1])],
            });
            if m.required_mm > 0.0 {
                v["gap_mm"] = json!(round(m.gap_mm));
                v["required_mm"] = json!(round(m.required_mm));
            }
            if let Some(d) = &m.detail {
                v["detail"] = json!(d);
            }
            v
        })
        .collect();
    let mut v = capped("markers", list);
    v["counts"] = json!(counts);
    if q.drc.is_empty() {
        v["note"] = json!("No DRC has run on this board yet, or it found nothing.");
    }
    Ok(v)
}

fn decoupling(q: &QueryInput, part: Option<&str>) -> Value {
    let b = q.board;
    let issues: Vec<String> = crate::placement::decoupling_report(b, q.decoupling)
        .iter()
        .filter(|i| part.is_none_or(|r| issue_mentions(i, r)))
        .map(|i| i.describe(b))
        .collect();
    let n = issues.len();
    let mut v = capped("issues", issues);
    v["issue_count"] = json!(n);
    v
}

fn part_rule_misses(q: &QueryInput, part: Option<&str>) -> Value {
    let b = q.board;
    let applies = |t: &crate::part_rules::PartRules| {
        b.footprints.values().any(|f| part.is_none_or(|r| f.reference == r) && t.applies_to(f))
    };
    let confirmed: usize = q.part_rules.iter().filter(|t| applies(t)).map(|t| t.rules.iter().filter(|r| r.confirmed).count()).sum();
    if confirmed == 0 {
        let what = part.map_or("the board".to_string(), |p| p.to_string());
        return json!({ "misses": [], "note": format!("No confirmed part-table rules apply to {what}, so there is nothing to check against.") });
    }
    let misses: Vec<String> = q
        .drc
        .iter()
        .filter(|m| m.kind == DrcKind::PartRule)
        .filter_map(|m| m.detail.clone())
        .filter(|d| part.is_none_or(|r| d.starts_with(&format!("{r}.")) || d.starts_with(&format!("{r}:"))))
        .collect();
    let n = misses.len();
    let mut v = capped("misses", misses);
    v["miss_count"] = json!(n);
    v["confirmed_rules"] = json!(confirmed);
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::DemoBoardGenerator;

    fn with<T>(f: impl FnOnce(&QueryInput) -> T) -> T {
        let board = DemoBoardGenerator::new().board();
        let ratsnest = crate::ratsnest::compute_ratsnest(&board);
        let ctx = AssistContext { net_classes: NetClass::defaults(), default_clearance_mm: 0.2, kicad_linked: false };
        let cfg = DecouplingConfig::default();
        f(&QueryInput { board: &board, ctx: &ctx, ratsnest: &ratsnest, drc: &[], decoupling: &cfg, part_rules: &[], blockers: None })
    }

    fn call(query: &str, names: &[&str]) -> QueryCall {
        QueryCall { query: query.into(), names: names.iter().map(|s| s.to_string()).collect() }
    }

    #[test]
    fn every_query_runs_with_no_names_or_says_what_it_needs() {
        with(|q| {
            for (name, _) in QUERIES {
                match run(q, &call(name, &[])) {
                    Ok(v) => assert!(v.is_object(), "{name}"),
                    Err(e) => assert!(e.contains("needs"), "{name}: {e}"),
                }
            }
        });
    }

    #[test]
    fn names_resolve_case_aside_and_by_leaf_and_bad_ones_name_the_closest() {
        with(|q| {
            let b = q.board;
            let (net, full) = b.nets.iter().find(|(id, _)| **id != 0).map(|(i, n)| (*i, n.clone())).unwrap();
            assert_eq!(resolve_net(b, &full.to_lowercase()), Ok(net));
            if full.contains('/') && b.nets.values().filter(|n| leaf(n) == leaf(&full)).count() == 1 {
                assert_eq!(resolve_net(b, leaf(&full)), Ok(net));
            }
            let r = b.footprints.keys().next().unwrap().clone();
            assert_eq!(resolve_part(b, &r.to_lowercase()), Ok(r.clone()));
            // One letter off: an error with the part among the closest.
            let typo = format!("{r}9");
            let e = run(q, &call("part_info", &[&typo])).unwrap_err();
            assert!(e.contains("closest") && e.contains(&r), "{e}");
            assert!(run(q, &call("net_info", &["NO_SUCH_NET_ANYWHERE"])).is_err());
            assert!(run(q, &call("layer_usage", &["In9.Cu"])).is_err());
            assert_eq!(resolve_layer("bottom"), Ok(LayerId::BCu));
            assert_eq!(resolve_layer("f.cu"), Ok(LayerId::FCu));
            assert!(run(q, &call("route_everything", &[])).unwrap_err().contains("net_info"));
            // Placeholders name nothing; a part asked for as a net is answered as a part.
            assert!(run(q, &call("overlaps", &["none"])).is_ok());
            assert_eq!(run(q, &call("net_info", &[&r])).unwrap()["part"], json!(r));
        });
    }

    #[test]
    fn part_and_net_queries_report_their_facts() {
        with(|q| {
            let b = q.board;
            let r = b.footprints.keys().next().unwrap().clone();
            let v = run(q, &call("part_info", &[&r])).unwrap();
            assert_eq!(v["part"], json!(r));
            assert_eq!(v["pad_count"], json!(b.footprints[&r].pads.len()));
            let (net, name) = q.ratsnest.iter().find(|(_, w)| !w.is_empty()).map(|(n, _)| (*n, b.net_name(*n).unwrap().to_string())).unwrap();
            let v = run(q, &call("net_info", &[&name])).unwrap();
            assert_eq!(v["unrouted_airwires"], json!(q.ratsnest[&net].len()));
            let v = run(q, &call("unrouted", &[&name])).unwrap();
            assert_eq!(v["airwire_count"], json!(q.ratsnest[&net].len()));
            let v = run(q, &call("unrouted", &[])).unwrap();
            assert!(v["airwires"].as_u64().unwrap() >= q.ratsnest[&net].len() as u64);
            let v = run(q, &call("find", &[&r])).unwrap();
            assert!(v["part_count"].as_u64().unwrap() >= 1);
        });
    }

    #[test]
    fn at_most_four_calls_run() {
        with(|q| {
            let calls: Vec<QueryCall> = (0..6).map(|_| call("placement_score", &[])).collect();
            assert_eq!(run_all(q, &calls).len(), CALLS_MAX);
        });
    }
}
