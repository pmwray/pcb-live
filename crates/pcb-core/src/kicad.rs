//! `.kicad_pcb` reader and a minimal writer (SPEC 9.2).
//!
//! The file is first split into its top-level items with a small
//! string-aware bracket scanner. Only the items `pcb-live` needs (layers,
//! nets, footprints, tracks, vias and Edge.Cuts graphics) go through
//! `lexpr`. This avoids building one cons list with tens of thousands of
//! elements, and skips zone fills, which can be megabytes of points.
//!
//! Nets: KiCad 8/9 files declare `(net <id> "<name>")` at the top level and
//! those IDs are kept. KiCad 10 names nets inline (`(net "GND")`) with no
//! IDs, so the parser numbers the names in sorted order from 1. Net 0 is
//! always the unnamed net `""`.
//!
//! Pad angles: KiCad stores a pad's angle *including* its footprint's
//! rotation. `local_rotation_deg` is that angle minus the footprint's, so
//! `rotation_deg = footprint rotation + local_rotation_deg` (SPEC 9.2).
//!
//! Numbers: `lexpr`'s float reader can be one ULP off, so before an item
//! goes to `lexpr` every bare numeric token is marked as a symbol (`179.45`
//! becomes `~179.45`) and read back with Rust's correctly rounded
//! `str::parse::<f64>`. KiCad never writes bare symbols starting with `~`.
//!
//! IDs: segments and vias get the FNV-1a hash of their KiCad UUID; items
//! with no UUID get a hash of their geometry. Pads get
//! [`crate::ids::pad_id`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use lexpr::Value;

use crate::geometry::{arc_points, arc_points_center, chain_outline};
use crate::ids::{fnv1a64, item_id_from_uuid, pad_id, parse_synthetic_uuid, synthetic_uuid};
use crate::model::{
    BoardSnapshot, Footprint, FpGraphic, GraphicShape, ItemId, LayerId, NetId, Pad, PadShape, TrackSegment, Via, Zone,
    ZoneKeepout, COPPER_LAYERS,
};
use crate::transform::normalize_deg;

#[derive(Debug, Clone, PartialEq)]
pub enum ParseError {
    /// The text is not a `(kicad_pcb ...)` S-expression.
    NotAKicadPcb,
    /// Brackets or quotes don't balance; the byte offset where it went wrong.
    Unbalanced(usize),
    /// `lexpr` rejected an item.
    Syntax { item: String, message: String },
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParseError::NotAKicadPcb => write!(f, "not a (kicad_pcb ...) file"),
            ParseError::Unbalanced(at) => write!(f, "unbalanced brackets or quotes near byte {at}"),
            ParseError::Syntax { item, message } => write!(f, "cannot parse ({item} ...): {message}"),
        }
    }
}

impl std::error::Error for ParseError {}

// ---------------------------------------------------------------------------
// Top-level splitting

/// Head symbol and full text of each top-level item inside `(kicad_pcb ...)`.
fn split_top_level(text: &str) -> Result<Vec<(&str, &str)>, ParseError> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= bytes.len() || bytes[i] != b'(' {
        return Err(ParseError::NotAKicadPcb);
    }
    let head_start = i + 1;
    let head_end = head_start
        + text[head_start..]
            .find(|c: char| c.is_whitespace() || c == '(' || c == ')')
            .unwrap_or(0);
    if &text[head_start..head_end] != "kicad_pcb" {
        return Err(ParseError::NotAKicadPcb);
    }
    let mut items = Vec::new();
    let mut depth = 1usize;
    let mut in_str = false;
    let mut item_start = 0usize;
    i = head_end;
    while i < bytes.len() {
        let c = bytes[i];
        if in_str {
            match c {
                b'\\' => i += 1,
                b'"' => in_str = false,
                _ => {}
            }
        } else {
            match c {
                b'"' => in_str = true,
                b'(' => {
                    depth += 1;
                    if depth == 2 {
                        item_start = i;
                    }
                }
                b')' => {
                    if depth == 0 {
                        return Err(ParseError::Unbalanced(i));
                    }
                    depth -= 1;
                    if depth == 1 {
                        let item = &text[item_start..=i];
                        let h = &item[1..];
                        let h_end = h
                            .find(|c: char| c.is_whitespace() || c == '(' || c == ')')
                            .unwrap_or(h.len());
                        items.push((&h[..h_end], item));
                    } else if depth == 0 {
                        return Ok(items);
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    Err(ParseError::Unbalanced(bytes.len()))
}

/// Byte ranges and heads of the direct children of one item `(head ...)`.
fn child_blocks(item: &str) -> Vec<(&str, std::ops::Range<usize>)> {
    let bytes = item.as_bytes();
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut in_str = false;
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if in_str {
            match c {
                b'\\' => i += 1,
                b'"' => in_str = false,
                _ => {}
            }
        } else {
            match c {
                b'"' => in_str = true,
                b'(' => {
                    depth += 1;
                    if depth == 2 {
                        start = i;
                    }
                }
                b')' => {
                    if depth == 2 {
                        let h = &item[start + 1..=i];
                        let end = h.find(|c: char| c.is_whitespace() || c == '(' || c == ')').unwrap_or(h.len());
                        out.push((&h[..end], start..i + 1));
                    }
                    depth = depth.saturating_sub(1);
                }
                _ => {}
            }
        }
        i += 1;
    }
    out
}

/// A zone's polygon blocks, read without lexpr: lexpr builds and drops
/// long lists recursively, and one filled plane has tens of thousands of
/// points, enough to overflow the stack.
struct ZonePolygons {
    /// The zone text with the polygon blocks removed.
    rest: String,
    outline: Vec<[f64; 2]>,
    /// `(layer name, points)` of each `filled_polygon`.
    fills: Vec<(String, Vec<[f64; 2]>)>,
}

fn split_zone(item: &str) -> ZonePolygons {
    let mut rest = String::with_capacity(item.len().min(4096));
    let mut outline = Vec::new();
    let mut fills = Vec::new();
    let mut last = 0;
    for (head, range) in child_blocks(item) {
        if head != "polygon" && head != "filled_polygon" {
            continue;
        }
        let block = &item[range.clone()];
        let pts = scan_xy(block);
        if head == "polygon" {
            if outline.is_empty() {
                outline = pts;
            }
        } else {
            fills.push((scan_layer(block).unwrap_or_default(), pts));
        }
        rest.push_str(&item[last..range.start]);
        last = range.end;
    }
    rest.push_str(&item[last..]);
    ZonePolygons { rest, outline, fills }
}

/// Every `(xy x y)` in `text`, in order.
fn scan_xy(text: &str) -> Vec<[f64; 2]> {
    let mut out = Vec::new();
    let mut s = text;
    while let Some(k) = s.find("(xy") {
        s = &s[k + 3..];
        let mut toks = s.split(|c: char| c.is_whitespace() || c == ')').filter(|t| !t.is_empty());
        if let (Some(x), Some(y)) = (toks.next(), toks.next()) {
            if let (Ok(x), Ok(y)) = (x.parse::<f64>(), y.parse::<f64>()) {
                out.push([x, y]);
            }
        }
    }
    out
}

/// The first `(layer "name")` in `text`.
fn scan_layer(text: &str) -> Option<String> {
    let k = text.find("(layer")?;
    let s = text[k + 6..].trim_start();
    let s = s.strip_prefix('"').unwrap_or(s);
    let end = s.find(['"', ')', ' '])?;
    Some(s[..end].to_string())
}

// ---------------------------------------------------------------------------
// Exact numbers

const NUM_MARK: char = '~';

fn is_number_token(t: &str) -> bool {
    let t = t.strip_prefix(['+', '-']).unwrap_or(t);
    let (mant, exp) = match t.find(['e', 'E']) {
        Some(i) => (&t[..i], Some(&t[i + 1..])),
        None => (t, None),
    };
    let mut digits = 0;
    let mut dots = 0;
    for c in mant.chars() {
        match c {
            '0'..='9' => digits += 1,
            '.' => dots += 1,
            _ => return false,
        }
    }
    if digits == 0 || dots > 1 {
        return false;
    }
    match exp {
        None => true,
        Some(e) => {
            let e = e.strip_prefix(['+', '-']).unwrap_or(e);
            !e.is_empty() && e.chars().all(|c| c.is_ascii_digit())
        }
    }
}

/// Copy of an item with each bare numeric token prefixed by [`NUM_MARK`].
fn mark_numbers(item: &str) -> String {
    let b = item.as_bytes();
    let mut out = String::with_capacity(item.len() + item.len() / 8);
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'"' {
            let start = i;
            i += 1;
            while i < b.len() && b[i] != b'"' {
                if b[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
            i = (i + 1).min(b.len());
            out.push_str(&item[start..i]);
        } else if c == b'(' || c == b')' || c.is_ascii_whitespace() {
            out.push(c as char);
            i += 1;
        } else {
            let start = i;
            while i < b.len() && !matches!(b[i], b'(' | b')' | b'"') && !b[i].is_ascii_whitespace() {
                i += 1;
            }
            let tok = &item[start..i];
            if is_number_token(tok) {
                out.push(NUM_MARK);
            }
            out.push_str(tok);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// lexpr helpers

fn elems(v: &Value) -> Vec<&Value> {
    v.list_iter().map(|it| it.collect()).unwrap_or_default()
}

fn head_of(v: &Value) -> Option<&str> {
    v.list_iter()?.next()?.as_symbol()
}

/// Child lists of `v` whose head symbol is `name`.
fn children<'a>(v: &'a Value, name: &'a str) -> impl Iterator<Item = &'a Value> + 'a {
    v.list_iter()
        .into_iter()
        .flatten()
        .skip(1)
        .filter(move |c| head_of(c) == Some(name))
}

fn child<'a>(v: &'a Value, name: &'a str) -> Option<&'a Value> {
    children(v, name).next()
}

/// A string, symbol or number as text.
fn atom(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.to_string()),
        Value::Symbol(s) => Some(s.strip_prefix(NUM_MARK).unwrap_or(s).to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// A marked numeric token, read exactly.
fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Symbol(s) => s.strip_prefix(NUM_MARK)?.parse().ok(),
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

/// A marked non-negative integer token.
fn int(v: &Value) -> Option<u64> {
    match v {
        Value::Symbol(s) => s.strip_prefix(NUM_MARK)?.parse().ok(),
        Value::Number(n) => n.as_u64(),
        _ => None,
    }
}

/// Numbers after the head: `(at 1 2 90)` -> `[1, 2, 90]`.
fn nums(v: &Value) -> Vec<f64> {
    elems(v).into_iter().skip(1).filter_map(num).collect()
}

fn child_xy(v: &Value, name: &str) -> Option<[f64; 2]> {
    let n = nums(child(v, name)?);
    (n.len() >= 2).then(|| [n[0], n[1]])
}

fn child_num(v: &Value, name: &str) -> Option<f64> {
    nums(child(v, name)?).first().copied()
}

/// First text argument of a child: `(layer "F.Cu")` -> `F.Cu`.
fn child_text(v: &Value, name: &str) -> Option<String> {
    elems(child(v, name)?).get(1).and_then(|a| atom(a))
}

fn uuid_of(v: &Value) -> Option<String> {
    child_text(v, "uuid").or_else(|| child_text(v, "tstamp"))
}

// ---------------------------------------------------------------------------
// Nets

#[derive(Debug, Clone)]
enum NetRef {
    None,
    Id(u32),
    Name(String),
}

/// `(net 3 "GND")`, `(net 3)` or `(net "GND")`.
fn net_ref(v: &Value) -> NetRef {
    let Some(n) = child(v, "net") else {
        return NetRef::None;
    };
    let e = elems(n);
    match e.get(1) {
        Some(v) if num(v).is_some() => int(v)
            .map(|id| NetRef::Id(id as u32))
            .unwrap_or(NetRef::None),
        Some(other) => atom(other).map(NetRef::Name).unwrap_or(NetRef::None),
        None => NetRef::None,
    }
}

struct NetTable {
    by_name: BTreeMap<String, NetId>,
    nets: BTreeMap<NetId, String>,
}

impl NetTable {
    fn resolve(&mut self, r: &NetRef) -> NetId {
        match r {
            NetRef::None => 0,
            NetRef::Id(id) => *id,
            NetRef::Name(name) => {
                if name.is_empty() {
                    return 0;
                }
                if let Some(id) = self.by_name.get(name) {
                    return *id;
                }
                // Named but not declared: give it the next free ID.
                let id = self.nets.keys().next_back().map_or(1, |k| k + 1);
                self.by_name.insert(name.clone(), id);
                self.nets.insert(id, name.clone());
                id
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Layers

struct LayerCtx {
    /// Copper layers this board has, in stack order.
    copper: Vec<LayerId>,
}

impl LayerCtx {
    /// Expand a `(layers ...)` entry: `*.Cu`, `F&B.Cu` and plain names.
    fn expand(&self, name: &str, out: &mut Vec<LayerId>) {
        match name {
            "*.Cu" => out.extend(self.copper.iter().copied()),
            "F&B.Cu" => out.extend([LayerId::FCu, LayerId::BCu]),
            n if n.starts_with("*.") || n.starts_with("F&B.") => {
                let suffix = &n[n.find('.').unwrap()..];
                for side in ["F", "B"] {
                    if let Some(l) = LayerId::from_kicad_name(&format!("{side}{suffix}")) {
                        out.push(l);
                    }
                }
            }
            n => {
                if let Some(l) = LayerId::from_kicad_name(n) {
                    out.push(l);
                }
            }
        }
    }
}

fn copper_from_layer_table(v: &Value) -> Vec<LayerId> {
    let mut found: Vec<LayerId> = elems(v)
        .into_iter()
        .skip(1)
        .filter_map(|e| {
            let parts = elems(e);
            parts.get(1).and_then(|n| atom(n)).and_then(|n| LayerId::from_kicad_name(&n))
        })
        .filter(LayerId::is_copper)
        .collect();
    found.sort_by_key(|l| l.copper_index());
    found.dedup();
    found
}

// ---------------------------------------------------------------------------
// Items

fn pad_shape(s: &str) -> PadShape {
    match s {
        "circle" => PadShape::Circle,
        "oval" => PadShape::Oval,
        "roundrect" => PadShape::RoundRect,
        // rect, trapezoid, custom, chamfered...
        _ => PadShape::Rect,
    }
}

fn parse_footprint(v: &Value, layers: &LayerCtx, nets: &mut NetTable) -> Footprint {
    let at = child(v, "at").map(nums).unwrap_or_default();
    let position = [at.first().copied().unwrap_or(0.0), at.get(1).copied().unwrap_or(0.0)];
    let rotation_deg = normalize_deg(at.get(2).copied().unwrap_or(0.0));
    let layer = child_text(v, "layer")
        .and_then(|n| LayerId::from_kicad_name(&n))
        .unwrap_or(LayerId::FCu);
    let kicad_uuid = uuid_of(v);

    let mut reference = String::new();
    let mut value = String::new();
    for p in children(v, "property") {
        let e = elems(p);
        let (Some(k), Some(val)) = (e.get(1).and_then(|x| atom(x)), e.get(2).and_then(|x| atom(x))) else {
            continue;
        };
        match k.as_str() {
            "Reference" => reference = val,
            "Value" => value = val,
            _ => {}
        }
    }
    for t in children(v, "fp_text") {
        let e = elems(t);
        let kind = e.get(1).and_then(|x| atom(x)).unwrap_or_default();
        let text = e.get(2).and_then(|x| atom(x)).unwrap_or_default();
        if kind == "reference" && reference.is_empty() {
            reference = text;
        } else if kind == "value" && value.is_empty() {
            value = text;
        }
    }

    let fp_key = kicad_uuid.clone().unwrap_or_else(|| reference.clone());
    let mut pads = Vec::new();
    for (index, p) in children(v, "pad").enumerate() {
        let e = elems(p);
        let number = e.get(1).and_then(|x| atom(x)).unwrap_or_default();
        let shape = pad_shape(&e.get(3).and_then(|x| atom(x)).unwrap_or_default());
        let pat = child(p, "at").map(nums).unwrap_or_default();
        let local_position = [pat.first().copied().unwrap_or(0.0), pat.get(1).copied().unwrap_or(0.0)];
        let abs_rot = pat.get(2).copied().unwrap_or(0.0);
        let size = child(p, "size").map(nums).unwrap_or_default();
        let size_mm = [size.first().copied().unwrap_or(0.0), size.get(1).copied().unwrap_or(0.0)];
        let mut pad_layers = Vec::new();
        if let Some(ls) = child(p, "layers") {
            for l in elems(ls).into_iter().skip(1).filter_map(atom) {
                layers.expand(&l, &mut pad_layers);
            }
        }
        let mut seen = BTreeSet::new();
        pad_layers.retain(|l| seen.insert(*l));
        pads.push(Pad {
            id: pad_id(&fp_key, index, &number),
            footprint_ref: reference.clone(),
            net_id: nets.resolve(&net_ref(p)),
            pad_number: number,
            local_position,
            local_rotation_deg: normalize_deg(abs_rot - rotation_deg),
            position: [0.0; 2],
            size_mm,
            rotation_deg: 0.0,
            shape,
            layers: pad_layers,
            pin_function: child_text(p, "pinfunction").unwrap_or_default(),
        });
    }
    let graphics = elems(v).into_iter().filter_map(parse_fp_graphic).collect();
    let mut fp = Footprint {
        reference,
        kicad_uuid,
        value,
        position,
        rotation_deg,
        layer,
        pads,
        graphics,
        locked: is_locked(v),
        group: None,
    };
    fp.recompute_pads();
    fp
}

/// An `fp_line`, `fp_arc`, `fp_circle`, `fp_rect` or `fp_poly`, in the
/// footprint's frame. `None` for other items and unknown layers.
fn parse_fp_graphic(v: &Value) -> Option<FpGraphic> {
    let head = head_of(v)?;
    if !matches!(head, "fp_line" | "fp_arc" | "fp_circle" | "fp_rect" | "fp_poly") {
        return None;
    }
    let layer = LayerId::from_kicad_name(&child_text(v, "layer")?)?;
    let width_mm = child(v, "stroke")
        .and_then(|s| child_num(s, "width"))
        .or_else(|| child_num(v, "width"))
        .unwrap_or(0.0);
    let filled = child_text(v, "fill").is_some_and(|f| f == "yes" || f == "solid");
    let shape = match head {
        "fp_line" => GraphicShape::Line { start: child_xy(v, "start")?, end: child_xy(v, "end")? },
        "fp_rect" => GraphicShape::Rect { start: child_xy(v, "start")?, end: child_xy(v, "end")? },
        "fp_circle" => GraphicShape::Circle { center: child_xy(v, "center")?, end: child_xy(v, "end")? },
        "fp_arc" => {
            let s = child_xy(v, "start")?;
            let e = child_xy(v, "end")?;
            match child_xy(v, "mid") {
                Some(mid) => GraphicShape::Arc { start: s, mid, end: e },
                // KiCad 5: (start <centre>) (end <arc start>) (angle <deg>).
                None => {
                    let pts = arc_points_center(s, e, e, None, Some(child_num(v, "angle")?));
                    GraphicShape::Arc { start: pts[0], mid: pts[pts.len() / 2], end: *pts.last()? }
                }
            }
        }
        _ => GraphicShape::Poly {
            points: children(child(v, "pts")?, "xy")
                .filter_map(|xy| {
                    let n = nums(xy);
                    (n.len() >= 2).then(|| [n[0], n[1]])
                })
                .collect(),
        },
    };
    Some(FpGraphic { layer, shape, width_mm, filled })
}

/// ID and kept UUID for a track or via.
fn item_identity(uuid: Option<String>, fallback: impl FnOnce() -> String) -> (ItemId, Option<String>) {
    match uuid {
        Some(u) => match parse_synthetic_uuid(&u) {
            Some(id) => (id, None),
            None => (item_id_from_uuid(&u), Some(u)),
        },
        None => (fnv1a64(&fallback()), None),
    }
}

/// `(locked yes)` (KiCad 7+) or a bare `locked` atom (older files).
fn is_locked(v: &Value) -> bool {
    child_text(v, "locked").is_some_and(|t| t == "yes")
        || elems(v).into_iter().skip(1).any(|e| head_of(e).is_none() && atom(e).is_some_and(|a| a == "locked"))
}

fn layer_of(v: &Value) -> LayerId {
    child_text(v, "layer")
        .and_then(|n| LayerId::from_kicad_name(&n))
        .unwrap_or(LayerId::FCu)
}

fn parse_segment(v: &Value, nets: &mut NetTable) -> TrackSegment {
    let start = child_xy(v, "start").unwrap_or_default();
    let end = child_xy(v, "end").unwrap_or_default();
    let width_mm = child_num(v, "width").unwrap_or(0.0);
    let layer = layer_of(v);
    let net_id = nets.resolve(&net_ref(v));
    let (id, kicad_uuid) = item_identity(uuid_of(v), || {
        format!("seg:{net_id}:{layer:?}:{start:?}:{end:?}:{width_mm}")
    });
    TrackSegment {
        id,
        kicad_uuid,
        net_id,
        layer,
        start,
        end,
        width_mm,
        locked: is_locked(v),
    }
}

/// A track arc becomes chords of at most 5°. The chords get derived IDs and
/// no KiCad UUID, since they are not KiCad items themselves.
fn parse_arc_track(v: &Value, nets: &mut NetTable) -> Vec<TrackSegment> {
    let start = child_xy(v, "start").unwrap_or_default();
    let mid = child_xy(v, "mid").unwrap_or(start);
    let end = child_xy(v, "end").unwrap_or_default();
    let width_mm = child_num(v, "width").unwrap_or(0.0);
    let layer = layer_of(v);
    let net_id = nets.resolve(&net_ref(v));
    let base = uuid_of(v).unwrap_or_else(|| format!("arc:{net_id}:{layer:?}:{start:?}:{end:?}"));
    let pts = arc_points(start, mid, end);
    pts.windows(2)
        .enumerate()
        .map(|(i, w)| TrackSegment {
            id: fnv1a64(&format!("{base}#chord{i}")),
            kicad_uuid: None,
            net_id,
            layer,
            start: w[0],
            end: w[1],
            width_mm,
            locked: is_locked(v),
        })
        .collect()
}

fn parse_via(v: &Value, nets: &mut NetTable) -> Via {
    let position = child_xy(v, "at").unwrap_or_default();
    let diameter_mm = child_num(v, "size").unwrap_or(0.0);
    let drill_mm = child_num(v, "drill").unwrap_or(0.0);
    let ls: Vec<LayerId> = child(v, "layers")
        .map(|l| {
            elems(l)
                .into_iter()
                .skip(1)
                .filter_map(atom)
                .filter_map(|n| LayerId::from_kicad_name(&n))
                .collect()
        })
        .unwrap_or_default();
    let start_layer = ls.first().copied().unwrap_or(LayerId::FCu);
    let end_layer = ls.get(1).copied().unwrap_or(LayerId::BCu);
    let net_id = nets.resolve(&net_ref(v));
    let (id, kicad_uuid) = item_identity(uuid_of(v), || {
        format!("via:{net_id}:{position:?}:{diameter_mm}")
    });
    Via {
        id,
        kicad_uuid,
        net_id,
        position,
        diameter_mm,
        drill_mm,
        start_layer,
        end_layer,
        locked: is_locked(v),
    }
}

/// A `(zone ...)`: one [`Zone`] per copper layer, with that layer's fill.
fn parse_zone(v: &Value, polys: ZonePolygons, layers: &LayerCtx, nets: &mut NetTable) -> Vec<Zone> {
    let mut on = Vec::new();
    if let Some(l) = child_text(v, "layer") {
        layers.expand(&l, &mut on);
    }
    if let Some(ls) = child(v, "layers") {
        for n in elems(ls).into_iter().skip(1).filter_map(atom) {
            layers.expand(&n, &mut on);
        }
    }
    on.retain(LayerId::is_copper);
    on.dedup();
    let net_id = match net_ref(v) {
        NetRef::None => child_text(v, "net_name").map_or(0, |n| nets.resolve(&NetRef::Name(n))),
        r => nets.resolve(&r),
    };
    let name = child_text(v, "name").unwrap_or_default();
    let outline = polys.outline;
    let keepout = child(v, "keepout").map(|k| {
        let banned = |what: &str| child_text(k, what).is_some_and(|s| s == "not_allowed");
        ZoneKeepout { tracks: banned("tracks"), vias: banned("vias"), copper_pour: banned("copperpour") }
    });
    let uuid = uuid_of(v);
    let fills: Vec<(LayerId, Vec<[f64; 2]>)> = polys
        .fills
        .into_iter()
        .filter_map(|(l, pts)| Some((LayerId::from_kicad_name(&l)?, pts)))
        .collect();
    on.into_iter()
        .map(|layer| {
            let key = format!("zone:{}:{layer:?}", uuid.clone().unwrap_or_else(|| format!("{net_id}:{outline:?}")));
            Zone {
                id: fnv1a64(&key),
                kicad_uuid: uuid.clone(),
                net_id,
                name: name.clone(),
                layer,
                outline: outline.clone(),
                filled: fills.iter().filter(|(l, _)| *l == layer).map(|(_, p)| p.clone()).collect(),
                keepout,
            }
        })
        .collect()
}

/// An Edge.Cuts graphic as a polyline, and whether it is closed.
fn edge_piece(head: &str, v: &Value) -> Option<(Vec<[f64; 2]>, bool)> {
    if child_text(v, "layer").as_deref() != Some("Edge.Cuts") {
        return None;
    }
    match head {
        "gr_line" => Some((vec![child_xy(v, "start")?, child_xy(v, "end")?], false)),
        "gr_rect" => {
            let a = child_xy(v, "start")?;
            let b = child_xy(v, "end")?;
            Some((vec![a, [b[0], a[1]], b, [a[0], b[1]]], true))
        }
        "gr_arc" => {
            let s = child_xy(v, "start")?;
            let e = child_xy(v, "end")?;
            match child_xy(v, "mid") {
                Some(m) => Some((arc_points(s, m, e), false)),
                // KiCad 5: (start <centre>) (end <arc start>) (angle <deg>).
                None => {
                    let angle = child_num(v, "angle")?;
                    // Sweep in the Y-down board frame, same sense as atan2 there.
                    Some((arc_points_center(s, e, e, None, Some(angle)), false))
                }
            }
        }
        "gr_circle" => {
            let c = child_xy(v, "center")?;
            let e = child_xy(v, "end")?;
            let mut pts = arc_points_center(c, e, e, None, Some(360.0));
            pts.pop();
            Some((pts, true))
        }
        "gr_poly" => {
            let pts: Vec<[f64; 2]> = children(child(v, "pts")?, "xy")
                .filter_map(|xy| {
                    let n = nums(xy);
                    (n.len() >= 2).then(|| [n[0], n[1]])
                })
                .collect();
            Some((pts, true))
        }
        _ => None,
    }
}

const PARSED_HEADS: &[&str] = &[
    "layers", "net", "footprint", "module", "segment", "arc", "via", "gr_line", "gr_rect",
    "gr_arc", "gr_circle", "gr_poly", "zone", "group",
];

/// Parse the text of a `.kicad_pcb` file (KiCad 8, 9 or 10).
pub fn parse_kicad_pcb(text: &str, board_name: &str) -> Result<BoardSnapshot, ParseError> {
    let mut parsed: Vec<(&str, Value)> = Vec::new();
    let mut zone_polys: Vec<ZonePolygons> = Vec::new();
    for (head, item) in split_top_level(text)? {
        if !PARSED_HEADS.contains(&head) {
            continue;
        }
        let owned;
        let item = if head == "zone" {
            let mut zp = split_zone(item);
            owned = std::mem::take(&mut zp.rest);
            zone_polys.push(zp);
            owned.as_str()
        } else {
            item
        };
        let v = lexpr::from_str(&mark_numbers(item)).map_err(|e| ParseError::Syntax {
            item: head.to_string(),
            message: e.to_string(),
        })?;
        parsed.push((head, v));
    }

    // Layers.
    let mut copper = parsed
        .iter()
        .find(|(h, _)| *h == "layers")
        .map(|(_, v)| copper_from_layer_table(v))
        .unwrap_or_default();
    if copper.is_empty() {
        copper = vec![LayerId::FCu, LayerId::BCu];
    }
    let layers = LayerCtx { copper };

    // Nets: declared IDs if the file has them, otherwise sorted names.
    let mut table = NetTable {
        by_name: BTreeMap::new(),
        nets: BTreeMap::from([(0, String::new())]),
    };
    let declared: Vec<(NetId, String)> = parsed
        .iter()
        .filter(|(h, _)| *h == "net")
        .filter_map(|(_, v)| {
            let e = elems(v);
            let id = int(e.get(1)?)? as NetId;
            let name = e.get(2).and_then(|x| atom(x)).unwrap_or_default();
            Some((id, name))
        })
        .collect();
    if declared.is_empty() {
        let mut names = BTreeSet::new();
        for (_, v) in &parsed {
            collect_net_names(v, &mut names);
        }
        for (i, name) in names.into_iter().filter(|n| !n.is_empty()).enumerate() {
            let id = i as NetId + 1;
            table.by_name.insert(name.clone(), id);
            table.nets.insert(id, name);
        }
    } else {
        for (id, name) in declared {
            if !name.is_empty() {
                table.by_name.entry(name.clone()).or_insert(id);
            }
            table.nets.insert(id, name);
        }
    }

    let mut board = BoardSnapshot {
        board_name: board_name.to_string(),
        ..BoardSnapshot::default()
    };
    let mut edges = Vec::new();
    let mut zone_polys = zone_polys.into_iter();
    for (head, v) in &parsed {
        match *head {
            "footprint" | "module" => {
                let mut fp = parse_footprint(v, &layers, &mut table);
                // References must be unique keys; number repeats ("H1#2").
                if board.footprints.contains_key(&fp.reference) {
                    let base = fp.reference.clone();
                    let mut k = 2;
                    while board.footprints.contains_key(&format!("{base}#{k}")) {
                        k += 1;
                    }
                    fp.reference = format!("{base}#{k}");
                    for p in &mut fp.pads {
                        p.footprint_ref = fp.reference.clone();
                    }
                }
                board.footprints.insert(fp.reference.clone(), fp);
            }
            "segment" => {
                let s = parse_segment(v, &mut table);
                board.segments.insert(s.id, s);
            }
            "arc" => {
                for s in parse_arc_track(v, &mut table) {
                    board.segments.insert(s.id, s);
                }
            }
            "via" => {
                let via = parse_via(v, &mut table);
                board.vias.insert(via.id, via);
            }
            "zone" => {
                let polys = zone_polys.next().expect("one polygon set per zone");
                for z in parse_zone(v, polys, &layers, &mut table) {
                    board.zones.insert(z.id, z);
                }
            }
            h if h.starts_with("gr_") => {
                if let Some(piece) = edge_piece(h, v) {
                    edges.push(piece);
                }
            }
            _ => {}
        }
    }
    board.outline = chain_outline(edges);
    board.nets = table.nets;
    assign_groups(&mut board, parsed.iter().filter(|(h, _)| *h == "group").map(|(_, v)| v));
    Ok(board)
}

/// Set each footprint's `group` from the board's `(group … (members …))`
/// items (SPEC 13.1). A footprint is a direct member of its innermost group.
fn assign_groups<'a>(board: &mut BoardSnapshot, groups: impl Iterator<Item = &'a Value>) {
    let mut of_uuid: BTreeMap<String, String> = BTreeMap::new();
    for (i, g) in groups.enumerate() {
        let id = uuid_of(g).or_else(|| child_text(g, "id")).unwrap_or_else(|| format!("group-{i}"));
        if let Some(m) = child(g, "members") {
            for u in elems(m).into_iter().skip(1).filter_map(atom) {
                of_uuid.insert(u, id.clone());
            }
        }
    }
    if of_uuid.is_empty() {
        return;
    }
    for fp in board.footprints.values_mut() {
        fp.group = fp.kicad_uuid.as_ref().and_then(|u| of_uuid.get(u)).cloned();
    }
}

fn collect_net_names(v: &Value, out: &mut BTreeSet<String>) {
    if head_of(v) == Some("net") {
        let e = elems(v);
        if let (Some(first), None) = (e.get(1), e.get(2)) {
            if let Some(name) = first.as_str() {
                out.insert(name.to_string());
            }
        }
        return;
    }
    if let Some(it) = v.list_iter() {
        for c in it {
            if c.is_cons() {
                collect_net_names(c, out);
            }
        }
    }
}

/// Read and parse a `.kicad_pcb` file; the board is named after the file.
#[cfg(not(target_arch = "wasm32"))]
pub fn parse_kicad_pcb_file(path: &std::path::Path) -> Result<BoardSnapshot, Box<dyn std::error::Error + Send + Sync>> {
    let text = std::fs::read_to_string(path)?;
    let name = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(parse_kicad_pcb(&text, &name)?)
}

// ---------------------------------------------------------------------------
// Writer

fn write_fp_graphic(o: &mut String, g: &FpGraphic) {
    let xy = |name: &str, p: [f64; 2]| format!("({name} {} {})", fmt_num(p[0]), fmt_num(p[1]));
    let (head, geom) = match &g.shape {
        GraphicShape::Line { start, end } => ("fp_line", format!("{} {}", xy("start", *start), xy("end", *end))),
        GraphicShape::Rect { start, end } => ("fp_rect", format!("{} {}", xy("start", *start), xy("end", *end))),
        GraphicShape::Circle { center, end } => ("fp_circle", format!("{} {}", xy("center", *center), xy("end", *end))),
        GraphicShape::Arc { start, mid, end } => (
            "fp_arc",
            format!("{} {} {}", xy("start", *start), xy("mid", *mid), xy("end", *end)),
        ),
        GraphicShape::Poly { points } => (
            "fp_poly",
            format!("(pts {})", points.iter().map(|p| xy("xy", *p)).collect::<Vec<_>>().join(" ")),
        ),
    };
    o.push_str(&format!(
        "\t\t({head} {geom} (stroke (width {}) (type solid)) (fill {}) (layer {}))\n",
        fmt_num(g.width_mm),
        if g.filled { "yes" } else { "no" },
        quote(g.layer.kicad_name().unwrap_or("Cmts.User"))
    ));
}

fn fmt_num(x: f64) -> String {
    // Rust's float Display is the shortest text that parses back to the
    // same f64, and never uses exponents.
    if x == 0.0 {
        "0".to_string()
    } else {
        format!("{x}")
    }
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

fn layer_list(ls: &[LayerId]) -> String {
    ls.iter()
        .filter_map(|l| l.kicad_name())
        .map(quote)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Write a minimal `.kicad_pcb` holding what a [`BoardSnapshot`] carries:
/// nets (KiCad 8-style numbered declarations, so IDs survive), footprints
/// with pads, segments, vias and the outline as an Edge.Cuts polygon.
/// Items without a KiCad UUID get a synthetic one that carries their ID.
///
/// It is meant for round-trip tests and debug dumps; KiCad can open it but
/// the footprints have no graphics or library links.
pub fn write_kicad_pcb(board: &BoardSnapshot) -> String {
    let mut o = String::new();
    o.push_str("(kicad_pcb\n\t(version 20240108)\n\t(generator \"pcb-live\")\n\t(layers\n");
    for l in COPPER_LAYERS {
        let ord = match l {
            LayerId::FCu => 0,
            LayerId::BCu => 2,
            LayerId::In1Cu => 4,
            LayerId::In2Cu => 6,
            LayerId::In3Cu => 8,
            _ => 10,
        };
        let used = board.pads().any(|p| p.on_layer(l))
            || board.segments.values().any(|s| s.layer == l)
            || board.vias.values().any(|v| v.on_layer(l))
            || board.zones.values().any(|z| z.layer == l)
            || l == LayerId::FCu
            || l == LayerId::BCu;
        if used {
            o.push_str(&format!("\t\t({ord} {} signal)\n", quote(l.kicad_name().unwrap())));
        }
    }
    o.push_str("\t\t(25 \"Edge.Cuts\" user)\n\t)\n");
    for (id, name) in &board.nets {
        o.push_str(&format!("\t(net {id} {})\n", quote(name)));
    }
    for fp in board.footprints.values() {
        o.push_str(&format!(
            "\t(footprint {}\n\t\t(layer {})\n",
            quote(&format!("pcb-live:{}", fp.reference)),
            quote(fp.layer.kicad_name().unwrap_or("F.Cu"))
        ));
        if let Some(u) = &fp.kicad_uuid {
            o.push_str(&format!("\t\t(uuid {})\n", quote(u)));
        }
        if fp.locked {
            o.push_str("\t\t(locked yes)\n");
        }
        o.push_str(&format!(
            "\t\t(at {} {} {})\n\t\t(property \"Reference\" {})\n\t\t(property \"Value\" {})\n",
            fmt_num(fp.position[0]),
            fmt_num(fp.position[1]),
            fmt_num(fp.rotation_deg),
            quote(&fp.reference),
            quote(&fp.value)
        ));
        for p in &fp.pads {
            let shape = match p.shape {
                PadShape::Rect => "rect",
                PadShape::Circle => "circle",
                PadShape::Oval => "oval",
                PadShape::RoundRect => "roundrect",
            };
            let kind = if p.copper_layers().count() > 1 { "thru_hole" } else { "smd" };
            let abs = normalize_deg(fp.rotation_deg + p.local_rotation_deg);
            let pinfn = if p.pin_function.is_empty() {
                String::new()
            } else {
                format!("\t\t\t(pinfunction {})\n", quote(&p.pin_function))
            };
            o.push_str(&format!(
                "\t\t(pad {} {kind} {shape}\n\t\t\t(at {} {} {})\n\t\t\t(size {} {})\n\t\t\t(layers {})\n\t\t\t(net {} {})\n{pinfn}\t\t)\n",
                quote(&p.pad_number),
                fmt_num(p.local_position[0]),
                fmt_num(p.local_position[1]),
                fmt_num(abs),
                fmt_num(p.size_mm[0]),
                fmt_num(p.size_mm[1]),
                layer_list(&p.layers),
                p.net_id,
                quote(board.net_name(p.net_id).unwrap_or(""))
            ));
        }
        for g in &fp.graphics {
            write_fp_graphic(&mut o, g);
        }
        o.push_str("\t)\n");
    }
    let uuid = |id: ItemId, k: &Option<String>| k.clone().unwrap_or_else(|| synthetic_uuid(id));
    let lock = |l: bool| if l { "\t\t(locked yes)\n" } else { "" };
    for s in board.segments.values() {
        o.push_str(&format!(
            "\t(segment\n{}\t\t(start {} {})\n\t\t(end {} {})\n\t\t(width {})\n\t\t(layer {})\n\t\t(net {})\n\t\t(uuid {})\n\t)\n",
            lock(s.locked),
            fmt_num(s.start[0]),
            fmt_num(s.start[1]),
            fmt_num(s.end[0]),
            fmt_num(s.end[1]),
            fmt_num(s.width_mm),
            quote(s.layer.kicad_name().unwrap_or("F.Cu")),
            s.net_id,
            quote(&uuid(s.id, &s.kicad_uuid))
        ));
    }
    for v in board.vias.values() {
        o.push_str(&format!(
            "\t(via\n{}\t\t(at {} {})\n\t\t(size {})\n\t\t(drill {})\n\t\t(layers {})\n\t\t(net {})\n\t\t(uuid {})\n\t)\n",
            lock(v.locked),
            fmt_num(v.position[0]),
            fmt_num(v.position[1]),
            fmt_num(v.diameter_mm),
            fmt_num(v.drill_mm),
            layer_list(&[v.start_layer, v.end_layer]),
            v.net_id,
            quote(&uuid(v.id, &v.kicad_uuid))
        ));
    }
    let pts = |o: &mut String, pts: &[[f64; 2]]| {
        o.push_str("(pts");
        for p in pts {
            o.push_str(&format!(" (xy {} {})", fmt_num(p[0]), fmt_num(p[1])));
        }
        o.push(')');
    };
    for z in board.zones.values() {
        let layer = quote(z.layer.kicad_name().unwrap_or("F.Cu"));
        o.push_str(&format!("\t(zone\n\t\t(net {})\n\t\t(layer {layer})\n", z.net_id));
        if let Some(u) = &z.kicad_uuid {
            o.push_str(&format!("\t\t(uuid {})\n", quote(u)));
        }
        if !z.name.is_empty() {
            o.push_str(&format!("\t\t(name {})\n", quote(&z.name)));
        }
        if let Some(k) = z.keepout {
            let rule = |banned: bool| if banned { "not_allowed" } else { "allowed" };
            o.push_str(&format!(
                "\t\t(keepout (tracks {}) (vias {}) (copperpour {}))\n",
                rule(k.tracks),
                rule(k.vias),
                rule(k.copper_pour)
            ));
        }
        if !z.outline.is_empty() {
            o.push_str("\t\t(polygon ");
            pts(&mut o, &z.outline);
            o.push_str(")\n");
        }
        for f in &z.filled {
            o.push_str(&format!("\t\t(filled_polygon (layer {layer}) "));
            pts(&mut o, f);
            o.push_str(")\n");
        }
        o.push_str("\t)\n");
    }
    if !board.outline.is_empty() {
        o.push_str("\t(gr_poly\n\t\t(pts");
        for p in &board.outline {
            o.push_str(&format!(" (xy {} {})", fmt_num(p[0]), fmt_num(p[1])));
        }
        o.push_str(")\n\t\t(layer \"Edge.Cuts\")\n\t)\n");
    }
    // Groups: footprints with a KiCad uuid only (members are named by uuid).
    let mut groups: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for fp in board.footprints.values() {
        if let (Some(g), Some(u)) = (&fp.group, &fp.kicad_uuid) {
            groups.entry(g).or_default().push(u);
        }
    }
    for (g, members) in groups {
        let m: Vec<String> = members.iter().map(|u| quote(u)).collect();
        o.push_str(&format!("\t(group \"\"\n\t\t(uuid {})\n\t\t(members {})\n\t)\n", quote(g), m.join(" ")));
    }
    o.push_str(")\n");
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitter_ignores_brackets_in_strings() {
        let t = "(kicad_pcb (version 1) (title_block (title \"a (b) \\\" c\")) (net 0 \"\"))";
        let items = split_top_level(t).unwrap();
        let heads: Vec<&str> = items.iter().map(|(h, _)| *h).collect();
        assert_eq!(heads, ["version", "title_block", "net"]);
    }

    #[test]
    fn number_tokens() {
        for t in ["0", "-1", "+2.5", "179.45", ".5", "1e-3", "2.5E+4"] {
            assert!(is_number_token(t), "{t}");
        }
        for t in ["F.Cu", "1.2.3", "e5", "-", "1e", "smd", "~x"] {
            assert!(!is_number_token(t), "{t}");
        }
        assert_eq!(
            mark_numbers("(at 1.5 -2 (s \"3 (4)\") smd 7)"),
            "(at ~1.5 ~-2 (s \"3 (4)\") smd ~7)"
        );
    }

    #[test]
    fn numbers_are_exact() {
        let v = lexpr::from_str(&mark_numbers("(x 24.103567896059626)")).unwrap();
        assert_eq!(nums(&v), [24.103567896059626]);
    }

    #[test]
    fn rejects_other_files() {
        assert_eq!(
            parse_kicad_pcb("(kicad_sch (version 1))", "x"),
            Err(ParseError::NotAKicadPcb)
        );
        assert!(matches!(
            parse_kicad_pcb("(kicad_pcb (version 1)", "x"),
            Err(ParseError::Unbalanced(_))
        ));
    }

    #[test]
    fn groups_round_trip() {
        let t = r#"(kicad_pcb (version 20240108)
            (net 0 "")
            (footprint "a:U" (layer "F.Cu") (uuid "fu") (at 0 0) (property "Reference" "U1"))
            (footprint "a:C" (layer "F.Cu") (uuid "fc") (at 1 0) (property "Reference" "C1"))
            (footprint "a:R" (layer "F.Cu") (uuid "fr") (at 2 0) (property "Reference" "R1"))
            (group "" (uuid "outer") (members "fr" "inner"))
            (group "pwr" (uuid "inner") (members "fu" "fc")))"#;
        let b = parse_kicad_pcb(t, "x").unwrap();
        assert_eq!(b.footprints["U1"].group.as_deref(), Some("inner"));
        assert_eq!(b.footprints["C1"].group.as_deref(), Some("inner"));
        assert_eq!(b.footprints["R1"].group.as_deref(), Some("outer"));
        let w = write_kicad_pcb(&b);
        let again = parse_kicad_pcb(&w, "x").unwrap();
        for r in ["U1", "C1", "R1"] {
            assert_eq!(again.footprints[r].group, b.footprints[r].group, "{r}");
        }
    }
}
