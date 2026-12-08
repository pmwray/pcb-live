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
//! * [`part_facts`]: the [`PartFacts`] packet for one part (14.7).
//! * [`link_spans`]: part, pin and net names in an answer, checked against
//!   the board (14.2).
//! * [`query`]: the read-only queries behind Ask the board (14.8).
//! * [`explain_drc`], [`explain_airwire`] and [`explain_part`]: the
//!   fixed-text templates,
//!   used when no model is loaded, as the model's examples and as the eval
//!   baseline.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::geometry::{dist, point_segment_distance};
use crate::model::{is_power_net_name, BoardSnapshot, Footprint, ItemId, LayerId, NetId};
use crate::rules::{DrcKind, DrcMarker, NetClass};

pub mod datasheet;
pub mod pinout;
pub mod query;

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

    /// What the button does, for the model's menu: which buttons fix
    /// something and which only look isn't in their labels.
    pub fn effect(&self) -> &'static str {
        match self {
            c if c.is_looking() => "only looks",
            ActionCommand::RouteConnection { .. } => "routes this connection, if there is room for it",
            ActionCommand::MoveFootprint { .. } => "moves the part to a better place, its own parts with it",
            ActionCommand::RerouteNets { .. } => "rips up and reroutes these tracks, to make room",
            ActionCommand::RipUpNets { .. } => "removes these tracks",
            ActionCommand::RefillZones => "refills the copper zones, which connects pads a zone should reach",
            _ => "only looks",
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

pub(crate) fn layer_name(l: LayerId) -> String {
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

// ----- part facts -----------------------------------------------------------

/// One pad of a part, as the model is told about it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PadFacts {
    pub pad: String,
    pub net: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pin_function: String,
}

/// A swap of the nets on two of the part's pads that shortens the wiring.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwapFacts {
    pub pad_a: String,
    pub pad_b: String,
    pub net_a: String,
    pub net_b: String,
    pub wire_gain_mm: f64,
    pub crossing_gain: i64,
}

/// The facts packet for one part (14.3, 14.7).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PartFacts {
    pub reference: String,
    pub value: String,
    pub position: [f64; 2],
    pub rotation_deg: f64,
    /// `top` or `bottom`.
    pub side: String,
    pub locked: bool,
    /// The pads, or for a part with more than [`PART_PADS_LISTED`], only
    /// those on listed unrouted nets and power nets.
    pub pads: Vec<PadFacts>,
    #[serde(default)]
    pub pad_count: usize,
    /// The part's decoupling caps (13.1), or for a cap, its owner.
    pub companions: Vec<String>,
    pub owner: Option<String>,
    /// The decoupling issues that name this part, as the DRC list words them.
    pub decoupling: Vec<String>,
    /// Signal nets of the part that still have airwires, at most
    /// [`PART_UNROUTED_LISTED`] of them.
    pub unrouted_nets: Vec<String>,
    #[serde(default)]
    pub unrouted_count: usize,
    /// Parts whose courtyards overlap this one.
    pub overlaps: Vec<String>,
    pub pin_swaps: Vec<SwapFacts>,
    /// Confirmed part-table rules the part misses (14.8a), as the DRC list
    /// words them. Left out when empty, so packets without tables read
    /// as before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub part_rule_misses: Vec<String>,
    pub actions: Vec<Action>,
}

/// Where to put `cap` so its rail pad sits next to `pin` (a pad of
/// another part): the nearest clear spot 1–2.5 mm out, away from the
/// owner's centre first, at the cap's own rotation and side. `None` when
/// every spot has a placement issue.
pub fn cap_spot(board: &BoardSnapshot, cap: &Footprint, rail: NetId, owner: &Footprint, pin: &str, max_mm: f64) -> Option<[f64; 2]> {
    let pin = owner.pads.iter().find(|p| p.pad_number == pin)?;
    let rp = cap.pads.iter().find(|p| p.net_id == rail)?;
    let off = [rp.position[0] - cap.position[0], rp.position[1] - cap.position[1]];
    let away = [pin.position[0] - owner.position[0], pin.position[1] - owner.position[1]];
    let mut dirs: Vec<[f64; 2]> = (0..8)
        .map(|k| {
            let (s, c) = crate::transform::sin_cos_deg(45.0 * k as f64);
            [c, s]
        })
        .collect();
    dirs.sort_by(|a, b| (b[0] * away[0] + b[1] * away[1]).total_cmp(&(a[0] * away[0] + a[1] * away[1])));
    let ignore = BTreeSet::from([cap.reference.clone()]);
    for d in [1.0, 1.5, 2.0, 2.5].into_iter().filter(|d| *d <= max_mm) {
        for dir in &dirs {
            let at = [pin.position[0] + dir[0] * d - off[0], pin.position[1] + dir[1] * d - off[1]];
            let mut f = cap.clone();
            f.position = at;
            f.recompute_pads();
            if crate::placement::check_placement(board, &f, &ignore).is_empty() {
                return Some(at);
            }
        }
    }
    None
}

/// Unrouted nets a part's packet lists, and how many get buttons: a
/// connector with dozens of unrouted nets would otherwise overflow a small
/// model's context with its packet and menu.
pub const PART_UNROUTED_LISTED: usize = 12;
pub const PART_UNROUTED_BUTTONS: usize = 4;
/// Parts with more pads than this list only the pads that matter.
pub const PART_PADS_LISTED: usize = 24;

fn add(out: &mut Vec<Action>, id: String, label: String, command: ActionCommand) {
    out.push(Action { id, label, command });
}

/// The facts packet for part `reference` (14.3, 14.7). `swap_pads` is the
/// part's pin swap group (12.3), if it has one.
pub fn part_facts(
    board: &BoardSnapshot,
    ctx: &AssistContext,
    decoupling: &crate::placement::DecouplingConfig,
    tables: &[crate::part_rules::PartRules],
    reference: &str,
    swap_pads: &[String],
) -> Option<PartFacts> {
    use crate::placement::{companions, decoupling_report, overlapping_pairs, suggest_pin_swaps, DecouplingIssue};
    let fp = board.footprints.get(reference)?;
    let net = |n: NetId| (n != 0).then(|| board.net_name(n).unwrap_or_default().to_string());
    let map = companions(board, decoupling);
    let issues: Vec<DecouplingIssue> = decoupling_report(board, decoupling)
        .into_iter()
        .filter(|i| match i {
            DecouplingIssue::PinWithoutCap { reference: r, .. } => r == reference,
            DecouplingIssue::CapFar { cap, owner, .. } => cap == reference || owner == reference,
            DecouplingIssue::CapUnowned { cap, .. } => cap == reference,
        })
        .collect();
    let mut actions = vec![Action {
        id: format!("select:{reference}"),
        label: format!("Select {reference}"),
        command: ActionCommand::SelectPart { reference: reference.to_string() },
    }];
    for i in &issues {
        match i {
            DecouplingIssue::PinWithoutCap { nearest_cap: Some((c, _)), .. } => {
                add(&mut actions, format!("select:{c}"), format!("Select {c}"), ActionCommand::SelectPart { reference: c.clone() });
            }
            DecouplingIssue::CapFar { cap, owner, pin, .. } => {
                let (Some(cf), Some(of)) = (board.footprints.get(cap), board.footprints.get(owner)) else { continue };
                let Some(link) = map.link(cap) else { continue };
                if let Some(at) = cap_spot(board, cf, link.rail, of, pin, decoupling.decap_max_mm) {
                    add(
                        &mut actions,
                        format!("move:{cap}"),
                        format!("Move {cap} next to {owner}.{pin}"),
                        ActionCommand::MoveFootprint { reference: cap.clone(), position: at, rotation_deg: cf.rotation_deg, layer: cf.layer },
                    );
                }
                add(&mut actions, format!("select:{cap}"), format!("Select {cap}"), ActionCommand::SelectPart { reference: cap.clone() });
            }
            _ => {}
        }
    }
    // Unrouted signal nets, and the airwires that end on this part.
    let ratsnest = crate::compute_ratsnest(board);
    let mut unrouted = Vec::new();
    for (n, wires) in &ratsnest {
        let Some(name) = net(*n) else { continue };
        if is_power_net_name(&name) || !fp.pads.iter().any(|p| p.net_id == *n) {
            continue;
        }
        unrouted.push(name.clone());
        if unrouted.len() > PART_UNROUTED_BUTTONS {
            continue;
        }
        add(&mut actions, format!("highlight:{name}"), format!("Highlight {name}"), ActionCommand::HighlightNet { net_name: name.clone() });
        let at_part = |q: [f64; 2]| fp.pads.iter().any(|p| p.net_id == *n && p.contains(q, 0.01));
        if let Some(w) = wires.iter().find(|w| at_part(w.from) || at_part(w.to)) {
            add(
                &mut actions,
                format!("route:{name}"),
                format!("Route {name}"),
                ActionCommand::RouteConnection { net_name: name.clone(), from: w.from, to: w.to },
            );
        }
        add(&mut actions, format!("reroute:{name}"), format!("Reroute {name}"), ActionCommand::RerouteNets { net_names: vec![name.clone()] });
    }
    let unrouted_count = unrouted.len();
    unrouted.truncate(PART_UNROUTED_LISTED);
    let pad_facts = |p: &crate::Pad| PadFacts { pad: p.pad_number.clone(), net: net(p.net_id), pin_function: p.pin_function.clone() };
    let pads: Vec<PadFacts> = if fp.pads.len() <= PART_PADS_LISTED {
        fp.pads.iter().map(pad_facts).collect()
    } else {
        fp.pads
            .iter()
            .filter(|p| {
                let n = net(p.net_id).unwrap_or_default();
                unrouted.contains(&n) || (!n.is_empty() && is_power_net_name(&n))
            })
            .map(pad_facts)
            .collect()
    };
    let overlaps: Vec<String> = overlapping_pairs(board)
        .into_iter()
        .filter_map(|(a, b)| if a == reference { Some(b) } else if b == reference { Some(a) } else { None })
        .collect();
    for o in &overlaps {
        add(&mut actions, format!("select:{o}"), format!("Select {o}"), ActionCommand::SelectPart { reference: o.clone() });
    }
    let pin_swaps = if swap_pads.len() >= 2 {
        suggest_pin_swaps(board, reference, swap_pads, 3)
            .into_iter()
            .map(|s| SwapFacts {
                pad_a: s.pad_a,
                pad_b: s.pad_b,
                net_a: net(s.net_a).unwrap_or_default(),
                net_b: net(s.net_b).unwrap_or_default(),
                wire_gain_mm: s.wire_gain_mm,
                crossing_gain: s.crossing_gain,
            })
            .collect()
    } else {
        Vec::new()
    };
    Some(PartFacts {
        reference: reference.to_string(),
        value: fp.value.clone(),
        position: fp.position,
        rotation_deg: fp.rotation_deg,
        side: if fp.layer == LayerId::BCu { "bottom".into() } else { "top".into() },
        locked: fp.locked,
        pads,
        pad_count: fp.pads.len(),
        companions: map.of_owner.get(reference).cloned().unwrap_or_default(),
        owner: map.owner_of.get(reference).cloned(),
        decoupling: issues.iter().map(|i| i.describe(board)).collect(),
        unrouted_nets: unrouted,
        unrouted_count,
        overlaps,
        pin_swaps,
        part_rule_misses: crate::part_rules::check_part_rules(board, tables, decoupling)
            .into_iter()
            .filter(|m| m.reference == reference)
            .map(|m| m.text)
            .collect(),
        actions: filter_menu(actions, ctx.kicad_linked),
    })
}

// ----- checked links --------------------------------------------------------

/// What a piece of answer text names (14.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Link {
    Text,
    Part(String),
    /// `ref.pad`.
    Pad(String, String),
    Net(String),
    /// Looks like a part reference, but no such part is on the board.
    Unknown,
}

fn word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn reference_shaped(r: &str) -> bool {
    let letters = r.chars().take_while(|c| c.is_ascii_uppercase()).count();
    (1..=3).contains(&letters) && r.len() > letters && r[letters..].chars().all(|c| c.is_ascii_digit())
}

/// The reference-shaped words in `text` (`U12`, `C203`, and the part of
/// `U1.17` before the dot), in order, without repeats.
pub fn reference_words(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for w in text.split(|c: char| !word_char(c)) {
        if reference_shaped(w) && !out.iter().any(|o| o == w) {
            out.push(w.to_string());
        }
    }
    out
}

/// Split `text` into plain text and the part references, `ref.pad` pins
/// and net names it mentions that are on the board, longest match first.
/// A word shaped like a reference (`U12`, `C203`) that isn't on the board
/// is `Link::Unknown`, to be struck through.
pub fn link_spans(board: &BoardSnapshot, text: &str) -> Vec<(String, Link)> {
    // Net names, longest first; short names (after the last `/`) too when
    // they are unique and at least two characters.
    let mut names: Vec<(String, String)> = Vec::new();
    let mut short_count: std::collections::BTreeMap<String, usize> = Default::default();
    for n in board.nets.values().filter(|n| !n.is_empty()) {
        names.push((n.clone(), n.clone()));
        let short = n.rsplit('/').next().unwrap_or(n);
        if short != n {
            *short_count.entry(short.to_string()).or_default() += 1;
        }
    }
    for n in board.nets.values().filter(|n| !n.is_empty()) {
        let short = n.rsplit('/').next().unwrap_or(n);
        if short != n && short.len() >= 2 && short_count.get(short) == Some(&1) && board.net_id(short).is_none() {
            names.push((short.to_string(), n.clone()));
        }
    }
    names.sort_by_key(|n| std::cmp::Reverse(n.0.len()));
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let boundary = |i: usize| i == 0 || !word_char(text[..i].chars().next_back().unwrap_or(' '));
    let end_ok = |j: usize| j >= text.len() || !word_char(text[j..].chars().next().unwrap_or(' '));
    let mut out: Vec<(String, Link)> = Vec::new();
    let mut plain = String::new();
    let mut k = 0;
    let push = |out: &mut Vec<(String, Link)>, plain: &mut String, s: &str, l: Link| {
        if !plain.is_empty() {
            out.push((std::mem::take(plain), Link::Text));
        }
        out.push((s.to_string(), l));
    };
    while k < chars.len() {
        let i = chars[k].0;
        let rest = &text[i..];
        if boundary(i) {
            if let Some((shown, full)) = names.iter().find(|(n, _)| rest.starts_with(n.as_str()) && end_ok(i + n.len())) {
                push(&mut out, &mut plain, shown, Link::Net(full.clone()));
                k = chars.partition_point(|(b, _)| *b < i + shown.len());
                continue;
            }
            // A word: `REF` or `REF.PAD`.
            let word: String = rest.chars().take_while(|c| word_char(*c) || *c == '.' || *c == '#').collect();
            let word = word.trim_end_matches('.');
            if !word.is_empty() {
                let (r, pad) = match word.split_once('.') {
                    Some((r, p)) => (r, Some(p)),
                    None => (word, None),
                };
                let fp = board.footprints.get(r);
                let shaped = reference_shaped(r);
                let link = match (fp, pad) {
                    (Some(f), Some(p)) if f.pads.iter().any(|q| q.pad_number == p) => Some((word.len(), Link::Pad(r.into(), p.into()))),
                    (Some(_), _) => Some((r.len(), Link::Part(r.into()))),
                    (None, _) if shaped => Some((r.len(), Link::Unknown)),
                    _ => None,
                };
                if let Some((len, l)) = link {
                    push(&mut out, &mut plain, &text[i..i + len], l);
                    k = chars.partition_point(|(b, _)| *b < i + len);
                    continue;
                }
                plain.push_str(word);
                k = chars.partition_point(|(b, _)| *b < i + word.len());
                continue;
            }
        }
        plain.push(chars[k].1);
        k += 1;
    }
    if !plain.is_empty() {
        out.push((plain, Link::Text));
    }
    out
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
        DrcKind::PartRule => format!(
            "Part rule: {}. The rule comes from the part's datasheet table, confirmed in the Inspector's Part rules.",
            f.detail.as_deref().unwrap_or("a confirmed datasheet rule is missed")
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
        DrcKind::Decoupling | DrcKind::PartRule => &["select_a", "centre"],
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

/// The template review of a part (14.7): decoupling first, then unrouted
/// nets, overlaps and pin swaps.
pub fn explain_part(f: &PartFacts) -> TemplateAnswer {
    let mut parts: Vec<String> = Vec::new();
    let mut prefs: Vec<String> = Vec::new();
    if !f.decoupling.is_empty() {
        parts.push(format!("Decoupling: {}.", f.decoupling.join("; ")));
        // The caps the issues name: move one closer, or look at it.
        let caps: Vec<String> = f.decoupling.iter().flat_map(|d| reference_words(d)).filter(|r| r.starts_with('C')).collect();
        prefs.extend(caps.iter().map(|c| format!("move:{c}")));
        prefs.extend(caps.iter().map(|c| format!("select:{c}")));
    } else if let Some(o) = &f.owner {
        parts.push(format!("{} decouples {o} and is within reach of its pin.", f.reference));
    } else if !f.companions.is_empty() {
        parts.push(format!("Its decoupling caps ({}) are all within reach of their pins.", f.companions.join(", ")));
    }
    if !f.unrouted_nets.is_empty() {
        let more = f.unrouted_count.saturating_sub(f.unrouted_nets.len());
        let tail = if more > 0 { format!(" and {more} more") } else { String::new() };
        parts.push(format!("Unrouted: {}{tail}.", f.unrouted_nets.join(", ")));
        prefs.extend(["route:".to_string(), "highlight:".to_string()]);
    }
    if !f.overlaps.is_empty() {
        parts.push(format!("Its courtyard overlaps {}.", f.overlaps.join(", ")));
    }
    if let Some(s) = f.pin_swaps.first() {
        parts.push(format!(
            "Swapping pads {} and {} ({} and {}) would save {:.1} mm of wiring; make it in the schematic and firmware.",
            s.pad_a, s.pad_b, s.net_a, s.net_b, s.wire_gain_mm
        ));
    }
    if !f.part_rule_misses.is_empty() {
        parts.push(format!("Its datasheet rules are missed: {}.", f.part_rule_misses.join("; ")));
    }
    if f.locked {
        parts.push("It is locked.".into());
    }
    if parts.is_empty() {
        parts.push(format!("{} ({}) has nothing to fix: its nets are routed and nothing overlaps it.", f.reference, f.value));
    }
    prefs.push(format!("select:{}", f.reference));
    prefs.push("select:".into());
    let prefs: Vec<&str> = prefs.iter().map(String::as_str).collect();
    TemplateAnswer { text: parts.join(" "), action_ids: pick(&f.actions, &prefs) }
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

    /// U1 with +3V3 pins 1 and 4, C1 near pin 1 and C2 far from pin 4.
    fn decap_board() -> BoardSnapshot {
        let mut b = BoardSnapshot::default();
        for (id, n) in [(1, "GND"), (2, "+3V3"), (3, "/Core and Bus/D3")] {
            b.nets.insert(id, n.into());
        }
        let fp = |r: &str, at: [f64; 2], pads: Vec<Pad>| Footprint {
            reference: r.into(),
            kicad_uuid: None,
            value: "x".into(),
            position: at,
            rotation_deg: 0.0,
            layer: LayerId::FCu,
            pads,
            graphics: vec![],
            locked: false,
            group: None,
        };
        b.footprints.insert(
            "U1".into(),
            fp("U1", [10.0, 10.0], vec![pad(1, "U1", "1", 2, [9.0, 10.0]), pad(2, "U1", "2", 1, [11.0, 10.0]), pad(3, "U1", "3", 3, [10.0, 11.0]), pad(4, "U1", "4", 2, [10.0, 17.0])]),
        );
        b.footprints.insert("C1".into(), fp("C1", [8.0, 10.0], vec![pad(10, "C1", "1", 2, [8.0, 10.0]), pad(11, "C1", "2", 1, [8.0, 11.0])]));
        b.footprints.insert("C2".into(), fp("C2", [10.0, 24.0], vec![pad(20, "C2", "1", 2, [10.0, 24.0]), pad(21, "C2", "2", 1, [10.0, 25.0])]));
        b.footprints.insert("R1".into(), fp("R1", [30.0, 11.0], vec![pad(30, "R1", "1", 3, [30.0, 11.0]), pad(31, "R1", "2", 0, [31.0, 11.0])]));
        b
    }

    #[test]
    fn part_facts_lead_with_decoupling_and_offer_a_cap_move() {
        let b = decap_board();
        let cfg = crate::placement::DecouplingConfig::default();
        let f = part_facts(&b, &AssistContext::default(), &cfg, &[], "U1", &[]).unwrap();
        assert_eq!(f.companions, vec!["C1", "C2"]);
        assert_eq!(f.decoupling, vec!["U1.4 (+3V3): nearest cap C2 at 7.0 mm", "C2: 7.0 mm from its pin U1.4"]);
        assert_eq!(f.unrouted_nets, vec!["/Core and Bus/D3"]);
        let mv = f.actions.iter().find(|a| a.id == "move:C2").expect("a move for the far cap");
        let ActionCommand::MoveFootprint { position, .. } = mv.command else { panic!() };
        assert!(dist(position, [10.0, 17.0]) <= 2.5 + 1e-9, "{position:?}");
        let t = explain_part(&f);
        assert!(t.text.starts_with("Decoupling: U1.4 (+3V3): nearest cap C2 at 7.0 mm; C2: 7.0 mm"), "{}", t.text);
        assert_eq!(t.action_ids[0], "move:C2");
        assert!(t.action_ids.contains(&"route:/Core and Bus/D3".to_string()));
        // A cap names its owner.
        let c = part_facts(&b, &AssistContext::default(), &cfg, &[], "C1", &[]).unwrap();
        assert_eq!(c.owner.as_deref(), Some("U1"));
        assert!(explain_part(&c).text.contains("decouples U1"));
    }

    #[test]
    fn a_part_with_many_unrouted_nets_gets_a_short_packet_and_menu() {
        // The demo board starts unrouted: U1 has 48 pads and many nets.
        let b = crate::demo::DemoBoardGenerator::new().board();
        let cfg = crate::placement::DecouplingConfig::default();
        let f = part_facts(&b, &AssistContext::default(), &cfg, &[], "U1", &[]).unwrap();
        assert!(f.unrouted_count > PART_UNROUTED_LISTED, "{}", f.unrouted_count);
        assert_eq!(f.unrouted_nets.len(), PART_UNROUTED_LISTED);
        assert_eq!(f.actions.iter().filter(|a| a.id.starts_with("highlight:")).count(), PART_UNROUTED_BUTTONS);
        assert_eq!(f.pad_count, 48);
        assert!(f.pads.len() < 48);
        assert!(explain_part(&f).text.contains("more."));
    }

    #[test]
    fn links_name_parts_pins_and_nets_and_strike_unknown_refs() {
        let b = decap_board();
        let spans = link_spans(&b, "Move C2 next to U1.4 on +3V3; D3 and U99 too.");
        let links: Vec<&Link> = spans.iter().map(|(_, l)| l).filter(|l| **l != Link::Text).collect();
        assert_eq!(
            links,
            vec![
                &Link::Part("C2".into()),
                &Link::Pad("U1".into(), "4".into()),
                &Link::Net("+3V3".into()),
                &Link::Net("/Core and Bus/D3".into()),
                &Link::Unknown
            ]
        );
        let joined: String = spans.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(joined, "Move C2 next to U1.4 on +3V3; D3 and U99 too.");
        // A full hierarchical name is one link.
        let spans = link_spans(&b, "net /Core and Bus/D3.");
        assert!(spans.contains(&("/Core and Bus/D3".to_string(), Link::Net("/Core and Bus/D3".into()))));
    }
}
