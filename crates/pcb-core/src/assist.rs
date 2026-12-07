//! Facts packets, action menus and templates for the web viewer's
//! assistant (SPEC 14.3, 14.4).
//!
//! Code computes the facts and makes every change; the model reads,
//! explains and proposes. Everything the model is told about the board is
//! built here, and every button it may offer comes from a menu built here,
//! chosen by [`Action::id`].
//!
//! * [`Action`], [`ActionCommand`] and [`filter_menu`]: the action
//!   buttons, and the KiCad-linked filter (14.4).
//! * [`drc_facts`]: the [`DrcFacts`] packet for one DRC marker (14.5).
//! * [`AirwireBlockers`]: what boxes in each end of an airwire (14.6); the
//!   router fills it, and [`airwire_facts`] wraps it in a packet.
//! * [`explain_drc`] and [`explain_airwire`]: the fixed-text templates,
//!   used when no model is loaded, as the model's examples and as the eval
//!   baseline.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::geometry::{dist, point_segment_distance};
use crate::model::{is_power_net_name, BoardSnapshot, Footprint, ItemId, LayerId, NetId};
use crate::rules::{DrcKind, DrcMarker, NetClass};

/// Parts and nets this close to a marker are its neighbours (14.3).
pub const NEARBY_MM: f64 = 2.0;

/// A part whose closest two pad centres are nearer than this is fine-pitch.
pub const FINE_PITCH_MM: f64 = 0.65;

/// Most action buttons under one answer (14.4).
pub const MAX_ACTIONS: usize = 3;

// ----- action buttons -------------------------------------------------------

/// The viewer command an action button runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum ActionCommand {
    /// Select a part and centre on it.
    SelectPart { reference: String },
    /// Select one copper item (track, via, pad or zone) and centre on it.
    SelectItem { item: ItemId },
    /// Centre the view on a point.
    Centre { at: [f64; 2] },
    /// Highlight a net.
    HighlightNet { net_name: String },
    /// Route one airwire (12.1).
    RouteConnection { net_name: String, from: [f64; 2], to: [f64; 2] },
    /// Move a part, with its companions (13.2).
    MoveFootprint { reference: String, position: [f64; 2], rotation_deg: f64, layer: LayerId },
    /// Rip up and reroute these nets.
    RerouteNets { net_names: Vec<String> },
    /// Rip up these nets.
    RipUpNets { net_names: Vec<String> },
    /// Refill the board's zones (12.6).
    RefillZones,
}

impl ActionCommand {
    /// Looking actions run on click; the others preview first (14.4).
    pub fn is_looking(&self) -> bool {
        matches!(
            self,
            ActionCommand::SelectPart { .. }
                | ActionCommand::SelectItem { .. }
                | ActionCommand::Centre { .. }
                | ActionCommand::HighlightNet { .. }
        )
    }

    /// Whether a KiCad-linked bridge offers this action: looking actions,
    /// one connection, moves, and a reroute of one signal net (14.4).
    pub fn allowed_when_kicad_linked(&self) -> bool {
        match self {
            ActionCommand::RouteConnection { .. } | ActionCommand::MoveFootprint { .. } => true,
            ActionCommand::RerouteNets { net_names } => {
                net_names.len() == 1 && !is_power_net_name(&net_names[0])
            }
            ActionCommand::RipUpNets { .. } | ActionCommand::RefillZones => false,
            c => c.is_looking(),
        }
    }
}

/// One action button that code offers with a facts packet.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Action {
    /// Stable within one packet; the model chooses by this.
    pub id: String,
    pub label: String,
    pub command: ActionCommand,
}

/// The menu as offered: duplicates (by ID) dropped, and on a KiCad-linked
/// bridge only the actions it allows (14.4).
pub fn filter_menu(actions: Vec<Action>, kicad_linked: bool) -> Vec<Action> {
    let mut seen = BTreeSet::new();
    actions
        .into_iter()
        .filter(|a| seen.insert(a.id.clone()))
        .filter(|a| !kicad_linked || a.command.allowed_when_kicad_linked())
        .collect()
}

/// Settings every packet builder needs.
#[derive(Debug, Clone, PartialEq)]
pub struct AssistContext {
    pub net_classes: Vec<NetClass>,
    /// The board's own clearance, for nets in no class.
    pub default_clearance_mm: f64,
    /// The head board came from a `BoardLoaded` with source `KiCad10Ipc`.
    pub kicad_linked: bool,
}

impl Default for AssistContext {
    fn default() -> Self {
        Self { net_classes: NetClass::defaults(), default_clearance_mm: 0.2, kicad_linked: false }
    }
}

// ----- items ----------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ItemKind {
    Track,
    Via,
    Pad,
    Zone,
}

/// One copper item, as the model is told about it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ItemFacts {
    pub kind: ItemKind,
    pub id: ItemId,
    /// `None` for net 0 (no net).
    pub net: Option<String>,
    pub net_class: Option<String>,
    /// Copper layers, by KiCad name.
    pub layers: Vec<String>,
    /// The owning part and pad, for pads.
    pub part: Option<String>,
    pub pad: Option<String>,
    /// Track width or via diameter.
    pub width_mm: Option<f64>,
}

impl ItemFacts {
    /// `track on /D3`, `via on GND`, `pad U3.4 (/D3)`, `zone GND`.
    pub fn describe(&self) -> String {
        let net = self.net.as_deref().unwrap_or("no net");
        match self.kind {
            ItemKind::Track => format!("track on {net}"),
            ItemKind::Via => format!("via on {net}"),
            ItemKind::Zone => format!("zone on {net}"),
            ItemKind::Pad => format!(
                "pad {}.{} ({net})",
                self.part.as_deref().unwrap_or("?"),
                self.pad.as_deref().unwrap_or("?")
            ),
        }
    }
}

fn layer_name(l: LayerId) -> String {
    l.kicad_name().map_or_else(|| format!("{l:?}"), str::to_string)
}

fn net_facts(board: &BoardSnapshot, ctx: &AssistContext, net: NetId) -> (Option<String>, Option<String>) {
    if net == 0 {
        return (None, None);
    }
    let name = board.net_name(net).map(str::to_string);
    let class = name.as_deref().and_then(|n| NetClass::find(&ctx.net_classes, n)).map(|c| c.name.clone());
    (name, class)
}

/// Facts for the copper item with this ID, if it is on the board.
pub fn item_facts(board: &BoardSnapshot, ctx: &AssistContext, id: ItemId) -> Option<ItemFacts> {
    let mk = |kind, net, layers: Vec<LayerId>, part: Option<&str>, pad: Option<&str>, width| {
        let (net, net_class) = net_facts(board, ctx, net);
        ItemFacts {
            kind,
            id,
            net,
            net_class,
            layers: layers.into_iter().map(layer_name).collect(),
            part: part.map(str::to_string),
            pad: pad.map(str::to_string),
            width_mm: width,
        }
    };
    if let Some(s) = board.segments.get(&id) {
        return Some(mk(ItemKind::Track, s.net_id, vec![s.layer], None, None, Some(s.width_mm)));
    }
    if let Some(v) = board.vias.get(&id) {
        let (a, b) = v.copper_span();
        return Some(mk(ItemKind::Via, v.net_id, crate::COPPER_LAYERS[a..=b].to_vec(), None, None, Some(v.diameter_mm)));
    }
    if let Some(z) = board.zones.get(&id) {
        return Some(mk(ItemKind::Zone, z.net_id, vec![z.layer], None, None, None));
    }
    let (fp, p) = board.footprints.values().find_map(|f| f.pads.iter().find(|p| p.id == id).map(|p| (f, p)))?;
    Some(mk(ItemKind::Pad, p.net_id, p.copper_layers().collect(), Some(&fp.reference), Some(&p.pad_number), None))
}

// ----- DRC facts ------------------------------------------------------------

/// A likely cause of a DRC marker that code can see (14.5). The model may
/// suggest others in words.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum DrcCause {
    /// The track has a copy on the same net and layer with the same ends.
    DuplicateSegment { segment: ItemId, copy: ItemId },
    /// One item is a pad of a part whose pads are closer than 0.65 mm.
    FinePitchPad { reference: String, pad: String, pitch_mm: f64 },
    /// A net class asks for more clearance than the board's own.
    ClassClearance { class: String, class_mm: f64, board_mm: f64 },
}

/// The facts packet for one DRC marker (14.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DrcFacts {
    pub kind: DrcKind,
    pub at: [f64; 2],
    pub layer: String,
    pub a: Option<ItemFacts>,
    pub b: Option<ItemFacts>,
    pub gap_mm: f64,
    pub required_mm: f64,
    /// The marker's own description, for decoupling markers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Parts and nets within 2 mm of the marker, sorted.
    pub nearby_parts: Vec<String>,
    pub nearby_nets: Vec<String>,
    pub causes: Vec<DrcCause>,
    pub actions: Vec<Action>,
}

/// Smallest centre-to-centre distance between two pads of `fp`.
pub fn pad_pitch(fp: &Footprint) -> Option<f64> {
    let mut best: Option<f64> = None;
    for (i, a) in fp.pads.iter().enumerate() {
        for b in &fp.pads[i + 1..] {
            let d = dist(a.position, b.position);
            if d > 1e-6 && best.is_none_or(|x| d < x) {
                best = Some(d);
            }
        }
    }
    best
}

fn nearby(board: &BoardSnapshot, at: [f64; 2], r: f64) -> (Vec<String>, Vec<String>) {
    let mut parts = BTreeSet::new();
    let mut nets: BTreeSet<NetId> = BTreeSet::new();
    for fp in board.footprints.values() {
        for p in &fp.pads {
            let (lo, hi) = p.bounds();
            let dx = (lo[0] - at[0]).max(at[0] - hi[0]).max(0.0);
            let dy = (lo[1] - at[1]).max(at[1] - hi[1]).max(0.0);
            if dx * dx + dy * dy <= r * r {
                parts.insert(fp.reference.clone());
                nets.insert(p.net_id);
            }
        }
    }
    for s in board.segments.values() {
        if point_segment_distance(at, s.start, s.end) - s.width_mm / 2.0 <= r {
            nets.insert(s.net_id);
        }
    }
    for v in board.vias.values() {
        if dist(at, v.position) - v.diameter_mm / 2.0 <= r {
            nets.insert(v.net_id);
        }
    }
    let nets = nets.into_iter().filter(|n| *n != 0).filter_map(|n| board.net_name(n)).map(str::to_string).collect();
    (parts.into_iter().collect(), nets)
}

fn causes(board: &BoardSnapshot, ctx: &AssistContext, m: &DrcMarker) -> Vec<DrcCause> {
    let mut out = Vec::new();
    for id in std::iter::once(m.a).chain(m.b) {
        if let Some(s) = board.segments.get(&id) {
            let same = |p: [f64; 2], q: [f64; 2]| dist(p, q) < 1e-3;
            let copy = board.segments.values().find(|o| {
                o.id != s.id
                    && o.net_id == s.net_id
                    && o.layer == s.layer
                    && ((same(o.start, s.start) && same(o.end, s.end)) || (same(o.start, s.end) && same(o.end, s.start)))
            });
            if let Some(o) = copy {
                out.push(DrcCause::DuplicateSegment { segment: s.id, copy: o.id });
            }
        }
        let pad = board.footprints.values().find_map(|f| f.pads.iter().find(|p| p.id == id).map(|p| (f, p)));
        if let Some((fp, p)) = pad {
            if let Some(pitch) = pad_pitch(fp).filter(|x| *x < FINE_PITCH_MM) {
                out.push(DrcCause::FinePitchPad {
                    reference: fp.reference.clone(),
                    pad: p.pad_number.clone(),
                    pitch_mm: pitch,
                });
            }
        }
    }
    if m.kind == DrcKind::Clearance && m.required_mm > ctx.default_clearance_mm + 1e-9 {
        let tightest = [m.a]
            .into_iter()
            .chain(m.b)
            .filter_map(|id| item_facts(board, ctx, id))
            .filter_map(|f| f.net.and_then(|n| NetClass::find(&ctx.net_classes, &n).cloned()))
            .max_by(|x, y| x.clearance_mm.total_cmp(&y.clearance_mm));
        if let Some(c) = tightest.filter(|c| c.clearance_mm > ctx.default_clearance_mm + 1e-9) {
            out.push(DrcCause::ClassClearance {
                class: c.name,
                class_mm: c.clearance_mm,
                board_mm: ctx.default_clearance_mm,
            });
        }
    }
    out
}

fn select_action(id: &str, f: &ItemFacts) -> Action {
    let command = match (&f.kind, &f.part) {
        (ItemKind::Pad, Some(r)) => ActionCommand::SelectPart { reference: r.clone() },
        _ => ActionCommand::SelectItem { item: f.id },
    };
    let label = match (&f.kind, &f.part) {
        (ItemKind::Pad, Some(r)) => format!("Select {r}"),
        _ => format!("Select the {}", f.describe()),
    };
    Action { id: id.to_string(), label, command }
}

fn drc_menu(board: &BoardSnapshot, m: &DrcMarker, a: Option<&ItemFacts>, b: Option<&ItemFacts>) -> Vec<Action> {
    let mut out = vec![Action { id: "centre".into(), label: "Centre on the marker".into(), command: ActionCommand::Centre { at: m.at } }];
    for (tag, f) in [("a", a), ("b", b)] {
        if let Some(f) = f {
            out.push(select_action(&format!("select_{tag}"), f));
        }
    }
    let mut nets: Vec<&str> = Vec::new();
    for f in [a, b].into_iter().flatten() {
        if let Some(n) = f.net.as_deref() {
            if !nets.contains(&n) {
                nets.push(n);
            }
        }
    }
    for n in &nets {
        out.push(Action {
            id: format!("highlight:{n}"),
            label: format!("Highlight {n}"),
            command: ActionCommand::HighlightNet { net_name: n.to_string() },
        });
    }
    // Reroute and rip up the nets of the tracks and vias involved, not of
    // pads (a pad doesn't move by rerouting).
    for f in [a, b].into_iter().flatten().filter(|f| matches!(f.kind, ItemKind::Track | ItemKind::Via)) {
        if let Some(n) = f.net.as_deref() {
            out.push(Action {
                id: format!("reroute:{n}"),
                label: format!("Reroute {n}"),
                command: ActionCommand::RerouteNets { net_names: vec![n.to_string()] },
            });
            out.push(Action {
                id: format!("ripup:{n}"),
                label: format!("Rip up {n}"),
                command: ActionCommand::RipUpNets { net_names: vec![n.to_string()] },
            });
        }
    }
    if m.kind == DrcKind::Unconnected && !board.zones.is_empty() {
        out.push(Action { id: "refill".into(), label: "Refill zones".into(), command: ActionCommand::RefillZones });
    }
    out
}

/// The facts packet for `marker` (14.3, 14.5).
pub fn drc_facts(board: &BoardSnapshot, ctx: &AssistContext, marker: &DrcMarker) -> DrcFacts {
    let a = item_facts(board, ctx, marker.a);
    let b = marker.b.and_then(|id| item_facts(board, ctx, id));
    let (nearby_parts, nearby_nets) = nearby(board, marker.at, NEARBY_MM);
    let actions = filter_menu(drc_menu(board, marker, a.as_ref(), b.as_ref()), ctx.kicad_linked);
    DrcFacts {
        kind: marker.kind,
        at: marker.at,
        layer: layer_name(marker.layer),
        causes: causes(board, ctx, marker),
        a,
        b,
        gap_mm: marker.gap_mm,
        required_mm: marker.required_mm,
        detail: marker.detail.clone(),
        nearby_parts,
        nearby_nets,
        actions,
    }
}

// ----- airwire blockers -----------------------------------------------------

/// Why one end of an airwire can't be left (14.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlockerKind {
    /// The pad can't leave on its own layer in any direction, and no via fits.
    BoxedIn,
    /// The pad can leave, but no via fits within 1.5 mm.
    NoViaRoom,
    /// The way out needs a layer the run excluded.
    LayerExcluded,
    /// The end can be left, but the path from it is closed off further on.
    PathBlocked,
}

/// An item that closes off an escape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Blocker {
    pub kind: ItemKind,
    pub id: ItemId,
    pub net: Option<String>,
    pub part: Option<String>,
    pub pad: Option<String>,
    pub layer: String,
}

impl Blocker {
    pub fn describe(&self) -> String {
        ItemFacts {
            kind: self.kind,
            id: self.id,
            net: self.net.clone(),
            net_class: None,
            layers: vec![self.layer.clone()],
            part: self.part.clone(),
            pad: self.pad.clone(),
            width_mm: None,
        }
        .describe()
    }
}

/// One end of a failed airwire.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EndBlockers {
    pub at: [f64; 2],
    /// The pad at this end, `ref.pad`, if there is one.
    pub pad: Option<String>,
    pub layer: String,
    pub class: BlockerKind,
    /// Directions the pad can leave on its own layer, in degrees (0 = +X,
    /// 90 = +Y, down in KiCad's frame).
    pub free_directions_deg: Vec<f64>,
    pub via_fits: bool,
    pub blockers: Vec<Blocker>,
    /// Layers the run excluded that would have given a way out.
    pub excluded_layers: Vec<String>,
}

/// What blocks each end of an airwire, as `pcb_router::blockers` reports it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AirwireBlockers {
    pub net: String,
    pub from: EndBlockers,
    pub to: EndBlockers,
}

/// The facts packet for a failed airwire (14.3, 14.6).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AirwireFacts {
    pub net: String,
    pub net_class: Option<String>,
    pub from: EndBlockers,
    pub to: EndBlockers,
    pub actions: Vec<Action>,
}

fn part_of(pad: &Option<String>) -> Option<&str> {
    pad.as_deref().and_then(|p| p.split_once('.')).map(|(r, _)| r)
}

/// Wrap the router's report in a packet with its action menu.
pub fn airwire_facts(board: &BoardSnapshot, ctx: &AssistContext, b: AirwireBlockers) -> AirwireFacts {
    let net_class = NetClass::find(&ctx.net_classes, &b.net).map(|c| c.name.clone());
    let mut menu = vec![
        Action {
            id: "highlight".into(),
            label: format!("Highlight {}", b.net),
            command: ActionCommand::HighlightNet { net_name: b.net.clone() },
        },
        Action {
            id: "route".into(),
            label: "Try this connection again".into(),
            command: ActionCommand::RouteConnection { net_name: b.net.clone(), from: b.from.at, to: b.to.at },
        },
    ];
    for (tag, end) in [("from", &b.from), ("to", &b.to)] {
        menu.push(Action { id: format!("centre_{tag}"), label: format!("Centre on {}", end.pad.as_deref().unwrap_or("this end")), command: ActionCommand::Centre { at: end.at } });
        if let Some(r) = part_of(&end.pad).filter(|r| board.footprints.contains_key(*r)) {
            menu.push(Action { id: format!("select:{r}"), label: format!("Select {r}"), command: ActionCommand::SelectPart { reference: r.to_string() } });
        }
        for bl in &end.blockers {
            if let Some(r) = bl.part.as_deref() {
                menu.push(Action { id: format!("select:{r}"), label: format!("Select {r}"), command: ActionCommand::SelectPart { reference: r.to_string() } });
            } else if let Some(n) = bl.net.as_deref() {
                menu.push(Action { id: format!("reroute:{n}"), label: format!("Reroute {n}"), command: ActionCommand::RerouteNets { net_names: vec![n.to_string()] } });
            }
        }
    }
    AirwireFacts { net: b.net, net_class, from: b.from, to: b.to, actions: filter_menu(menu, ctx.kicad_linked) }
}

// ----- templates ------------------------------------------------------------

/// A fixed-text answer and the action buttons it offers, by ID.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TemplateAnswer {
    pub text: String,
    pub action_ids: Vec<String>,
}

/// The first `MAX_ACTIONS` of `prefs` that the packet offers, in order of
/// preference; a preference ending in `:` matches any ID with that prefix.
fn pick(actions: &[Action], prefs: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in prefs {
        for a in actions {
            let hit = if p.ends_with(':') { a.id.starts_with(p) } else { a.id == *p };
            if hit && !out.contains(&a.id) && out.len() < MAX_ACTIONS {
                out.push(a.id.clone());
            }
        }
    }
    out
}

fn describe_opt(f: &Option<ItemFacts>) -> String {
    f.as_ref().map_or_else(|| "an item".to_string(), ItemFacts::describe)
}

/// The template explanation for a DRC marker (14.3, 14.5).
pub fn explain_drc(f: &DrcFacts) -> TemplateAnswer {
    let a = describe_opt(&f.a);
    let mut text = match f.kind {
        DrcKind::Clearance => format!(
            "The {a} is {:.3} mm from the {} on {}, but needs {:.3} mm.",
            f.gap_mm,
            describe_opt(&f.b),
            f.layer,
            f.required_mm
        ),
        DrcKind::Edge => format!(
            "The {a} is {:.3} mm from the board edge on {}, but needs {:.3} mm.",
            f.gap_mm, f.layer, f.required_mm
        ),
        DrcKind::Unconnected => format!(
            "The {a} belongs to a plane net, but the plane on {} doesn't reach it.",
            f.layer
        ),
        DrcKind::Decoupling => format!(
            "Decoupling: {}. A decoupling cap should sit within {:.1} mm of the pin it serves; move the cap next to it, or add one.",
            f.detail.as_deref().unwrap_or("a rail pin has no cap nearby"),
            f.required_mm
        ),
    };
    for c in &f.causes {
        text.push(' ');
        text.push_str(&match c {
            DrcCause::DuplicateSegment { .. } => {
                "The track has an exact copy on the same net, often left by an earlier route or import; delete one of them.".to_string()
            }
            DrcCause::FinePitchPad { reference, pad, pitch_mm } => format!(
                "{reference}.{pad} is on a fine-pitch part ({pitch_mm:.2} mm pitch), so a track passing it has little room."
            ),
            DrcCause::ClassClearance { class, class_mm, board_mm } => format!(
                "The {class} net class asks for {class_mm:.3} mm, more than the board's {board_mm:.3} mm."
            ),
        });
    }
    if f.kind == DrcKind::Unconnected {
        text.push_str(" Refilling the zones, or adding a via or track to the plane, connects it.");
    }
    let prefs: &[&str] = match f.kind {
        DrcKind::Unconnected => &["refill", "select_a", "centre"],
        DrcKind::Decoupling => &["select_a", "centre"],
        _ => &["reroute:", "select_a", "select_b", "centre"],
    };
    TemplateAnswer { text, action_ids: pick(&f.actions, prefs) }
}

fn end_name(e: &EndBlockers) -> String {
    e.pad.clone().unwrap_or_else(|| format!("({:.2}, {:.2})", e.at[0], e.at[1]))
}

fn blocker_list(e: &EndBlockers) -> String {
    let names: Vec<String> = e.blockers.iter().take(4).map(Blocker::describe).collect();
    match names.len() {
        0 => String::new(),
        _ => format!(" It is closed off by the {}.", names.join(", the ")),
    }
}

/// The template sentence for one blocked end.
pub fn explain_end(e: &EndBlockers) -> String {
    let name = end_name(e);
    let mut s = match e.class {
        BlockerKind::BoxedIn => format!("{name} is boxed in on {}: it can't leave in any direction and no via fits within 1.5 mm.", e.layer),
        BlockerKind::NoViaRoom => format!("{name} can leave on {}, but no via fits within 1.5 mm to change layer.", e.layer),
        BlockerKind::LayerExcluded => format!(
            "{name} has a way out only on {}, which this run excluded.",
            if e.excluded_layers.is_empty() { "an excluded layer".to_string() } else { e.excluded_layers.join(", ") }
        ),
        BlockerKind::PathBlocked => format!("{name} can be left, but the way on from it is closed off."),
    };
    s.push_str(&blocker_list(e));
    s
}

/// The template explanation for a failed airwire (14.3, 14.6).
pub fn explain_airwire(f: &AirwireFacts) -> TemplateAnswer {
    let mut text = format!("{} couldn't be routed. ", f.net);
    text.push_str(&explain_end(&f.from));
    if f.to.class != BlockerKind::PathBlocked || !f.to.blockers.is_empty() || f.from.class == BlockerKind::PathBlocked {
        text.push(' ');
        text.push_str(&explain_end(&f.to));
    }
    let way_out = match (f.from.class, f.to.class) {
        (BlockerKind::LayerExcluded, _) | (_, BlockerKind::LayerExcluded) => " Allowing the excluded layer gives it a way out.",
        (BlockerKind::BoxedIn, _) | (_, BlockerKind::BoxedIn) => {
            " Shove the named tracks in KiCad's interactive router, swap pins, or move the part to make room."
        }
        (BlockerKind::NoViaRoom, _) | (_, BlockerKind::NoViaRoom) => " Moving the named tracks or a nearby part makes room for a via.",
        _ => " Rerouting the blocking nets, or moving a part, may open the path.",
    };
    text.push_str(way_out);
    TemplateAnswer { text, action_ids: pick(&f.actions, &["select:", "reroute:", "route", "centre_from"]) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Pad, PadShape, TrackSegment};

    fn pad(id: ItemId, r: &str, n: &str, net: NetId, at: [f64; 2]) -> Pad {
        Pad {
            id,
            footprint_ref: r.into(),
            pad_number: n.into(),
            net_id: net,
            local_position: at,
            local_rotation_deg: 0.0,
            position: at,
            size_mm: [0.3, 0.3],
            rotation_deg: 0.0,
            shape: PadShape::Rect,
            layers: vec![LayerId::FCu],
            pin_function: String::new(),
        }
    }

    fn seg(id: ItemId, net: NetId, a: [f64; 2], b: [f64; 2]) -> TrackSegment {
        TrackSegment { id, kicad_uuid: None, net_id: net, layer: LayerId::FCu, start: a, end: b, width_mm: 0.2, locked: false }
    }

    fn board() -> BoardSnapshot {
        let mut b = BoardSnapshot::default();
        for (id, n) in [(1, "/D3"), (2, "/D4"), (3, "GND")] {
            b.nets.insert(id, n.into());
        }
        b.footprints.insert(
            "U1".into(),
            Footprint {
                reference: "U1".into(),
                kicad_uuid: None,
                value: "MCU".into(),
                position: [10.0, 10.0],
                rotation_deg: 0.0,
                layer: LayerId::FCu,
                pads: vec![pad(100, "U1", "1", 2, [10.0, 10.0]), pad(101, "U1", "2", 3, [10.5, 10.0])],
                graphics: vec![],
                locked: false,
                group: None,
            },
        );
        b.segments.insert(1, seg(1, 1, [9.0, 10.3], [12.0, 10.3]));
        b.segments.insert(2, seg(2, 1, [12.0, 10.3], [9.0, 10.3]));
        b
    }

    fn marker() -> DrcMarker {
        DrcMarker { kind: DrcKind::Clearance, a: 1, b: Some(100), layer: LayerId::FCu, at: [10.0, 10.2], gap_mm: 0.05, required_mm: 0.2, detail: None }
    }

    #[test]
    fn drc_facts_name_items_causes_and_neighbours() {
        let f = drc_facts(&board(), &AssistContext::default(), &marker());
        assert_eq!(f.a.as_ref().unwrap().describe(), "track on /D3");
        assert_eq!(f.b.as_ref().unwrap().describe(), "pad U1.1 (/D4)");
        assert_eq!(f.layer, "F.Cu");
        assert_eq!(f.nearby_parts, vec!["U1"]);
        assert_eq!(f.nearby_nets, vec!["/D3", "/D4", "GND"]);
        assert!(f.causes.contains(&DrcCause::DuplicateSegment { segment: 1, copy: 2 }));
        assert!(f.causes.iter().any(|c| matches!(c, DrcCause::FinePitchPad { pad, .. } if pad == "1")));
        let ids: Vec<&str> = f.actions.iter().map(|a| a.id.as_str()).collect();
        assert!(ids.contains(&"reroute:/D3") && ids.contains(&"ripup:/D3") && ids.contains(&"select_b"));
        // Pads' nets aren't rerouted.
        assert!(!ids.contains(&"reroute:/D4"));
    }

    #[test]
    fn class_clearance_is_a_cause() {
        let mut ctx = AssistContext::default();
        ctx.net_classes.push(NetClass { name: "Bus".into(), pattern: "D*".into(), clearance_mm: 0.3, ..NetClass::defaults().remove(0) });
        let m = DrcMarker { required_mm: 0.3, ..marker() };
        let f = drc_facts(&board(), &ctx, &m);
        assert!(f.causes.contains(&DrcCause::ClassClearance { class: "Bus".into(), class_mm: 0.3, board_mm: 0.2 }));
        assert_eq!(f.a.unwrap().net_class.as_deref(), Some("Bus"));
    }

    #[test]
    fn kicad_link_drops_ripups_and_power_or_multi_net_reroutes() {
        let a = |id: &str, command| Action { id: id.into(), label: id.into(), command };
        let menu = vec![
            a("centre", ActionCommand::Centre { at: [0.0, 0.0] }),
            a("centre", ActionCommand::Centre { at: [1.0, 1.0] }),
            a("ripup", ActionCommand::RipUpNets { net_names: vec!["/D3".into()] }),
            a("r1", ActionCommand::RerouteNets { net_names: vec!["/D3".into()] }),
            a("r2", ActionCommand::RerouteNets { net_names: vec!["/D3".into(), "/D4".into()] }),
            a("r3", ActionCommand::RerouteNets { net_names: vec!["+3V3".into()] }),
            a("refill", ActionCommand::RefillZones),
            a("route", ActionCommand::RouteConnection { net_name: "/D3".into(), from: [0.0; 2], to: [1.0; 2] }),
        ];
        let ids = |m: Vec<Action>| m.into_iter().map(|a| a.id).collect::<Vec<_>>();
        assert_eq!(ids(filter_menu(menu.clone(), true)), vec!["centre", "r1", "route"]);
        assert_eq!(filter_menu(menu, false).len(), 7);
    }

    #[test]
    fn every_drc_kind_has_a_template_with_offered_actions() {
        let b = board();
        for kind in [DrcKind::Clearance, DrcKind::Edge, DrcKind::Unconnected, DrcKind::Decoupling] {
            let m = DrcMarker { kind, b: if kind == DrcKind::Clearance { Some(100) } else { None }, ..marker() };
            for linked in [false, true] {
                let ctx = AssistContext { kicad_linked: linked, ..AssistContext::default() };
                let f = drc_facts(&b, &ctx, &m);
                let t = explain_drc(&f);
                assert!(!t.text.is_empty());
                assert!(!t.action_ids.is_empty() && t.action_ids.len() <= MAX_ACTIONS, "{kind:?}");
                assert!(t.action_ids.iter().all(|id| f.actions.iter().any(|a| &a.id == id)));
            }
        }
        let t = explain_drc(&drc_facts(&b, &AssistContext::default(), &marker()));
        assert!(t.text.starts_with("The track on /D3 is 0.050 mm from the pad U1.1 (/D4) on F.Cu"), "{}", t.text);
        assert_eq!(t.action_ids[0], "reroute:/D3");
    }

    fn end(class: BlockerKind) -> EndBlockers {
        EndBlockers {
            at: [10.0, 10.0],
            pad: Some("U1.1".into()),
            layer: "F.Cu".into(),
            class,
            free_directions_deg: vec![],
            via_fits: false,
            blockers: vec![Blocker { kind: ItemKind::Track, id: 1, net: Some("/D3".into()), part: None, pad: None, layer: "F.Cu".into() }],
            excluded_layers: if class == BlockerKind::LayerExcluded { vec!["In1.Cu".into()] } else { vec![] },
        }
    }

    #[test]
    fn every_blocker_kind_has_a_template() {
        let b = board();
        for class in [BlockerKind::BoxedIn, BlockerKind::NoViaRoom, BlockerKind::LayerExcluded, BlockerKind::PathBlocked] {
            let ab = AirwireBlockers { net: "/D4".into(), from: end(class), to: end(BlockerKind::PathBlocked) };
            let f = airwire_facts(&b, &AssistContext { kicad_linked: true, ..Default::default() }, ab);
            let t = explain_airwire(&f);
            assert!(t.text.contains("track on /D3"), "{}", t.text);
            assert!(!t.action_ids.is_empty());
            assert!(t.action_ids.iter().all(|id| f.actions.iter().any(|a| &a.id == id)));
            assert!(f.actions.iter().all(|a| a.command.allowed_when_kicad_linked()));
        }
        let ab = AirwireBlockers { net: "/D4".into(), from: end(BlockerKind::BoxedIn), to: end(BlockerKind::PathBlocked) };
        let t = explain_airwire(&airwire_facts(&b, &AssistContext::default(), ab));
        assert!(t.text.contains("U1.1 is boxed in on F.Cu"), "{}", t.text);
        assert_eq!(t.action_ids[0], "select:U1");
    }

    #[test]
    fn packets_round_trip_as_json() {
        let f = drc_facts(&board(), &AssistContext::default(), &marker());
        let s = serde_json::to_string(&f).unwrap();
        assert_eq!(serde_json::from_str::<DrcFacts>(&s).unwrap(), f);
    }
}
