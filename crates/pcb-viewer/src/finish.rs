//! SPEC 12 in the viewer: routing one connection (with undo), zone refill,
//! pin swap suggestions, the length report and the measure tool. The
//! drawing and panels for them live in `canvas` and `panels`.

use std::collections::BTreeMap;

use pcb_core::placement::{suggest_pin_swaps, swap_group_pads, PinSwap};
use pcb_core::zonefill::{self, FillConfig};
use pcb_core::{BoardEvent, BridgeCommand, Connection, EventSource, NetClass, NetId, SpatialItem, TrackSegment, Via, WsClientMessage};
use serde::{Deserialize, Serialize};

use crate::state::{SourceMode, UndoEntry, ViewerState, UNDO_LIMIT};

/// Stage label prefix of a "Route this connection" run; the bridge uses
/// it too, so a remote run is recognised when it starts.
pub const ROUTE_CONNECTION_LABEL: &str = "Route connection";

/// The copper one "Route this connection" added (SPEC 12.1).
#[derive(Clone, Debug, PartialEq)]
pub struct RouteRecord {
    pub label: String,
    pub segments: Vec<TrackSegment>,
    pub vias: Vec<Via>,
}

/// Pads of one part that firmware can reassign (SPEC 12.3).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SwapGroup {
    pub reference: String,
    /// Pad numbers, ranges and pin-function globs: `2-9, 11, GPIO*`.
    pub pads: String,
}

/// Nets whose routed lengths should match (SPEC 12.4).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LengthGroup {
    pub name: String,
    /// Comma-separated net-name globs, as for net classes.
    pub pattern: String,
    /// Skew above this shows red.
    pub max_skew_mm: Option<f64>,
}

impl LengthGroup {
    pub fn matches(&self, net_name: &str) -> bool {
        let class = NetClass { pattern: self.pattern.clone(), ..NetClass::defaults().remove(0) };
        class.matches(net_name)
    }
}

/// One end of a measurement: where it snapped, and the copper item there.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MeasurePoint {
    pub at: [f64; 2],
    pub item: Option<SpatialItem>,
}

/// The measure tool (SPEC 12.9): on while `Some`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Measure {
    pub a: Option<MeasurePoint>,
    pub b: Option<MeasurePoint>,
}

/// One row of the Lengths panel.
#[derive(Clone, Debug, PartialEq)]
pub struct LengthRow {
    pub net: NetId,
    pub name: String,
    pub routed_mm: f64,
    pub vias: usize,
    pub unrouted_mm: f64,
}

fn dist(a: [f64; 2], b: [f64; 2]) -> f64 {
    (b[0] - a[0]).hypot(b[1] - a[1])
}

impl ViewerState {
    // ----- 12.1 route one connection ----------------------------------------

    /// Route the selected airwire, embedded or on the bridge.
    pub fn route_connection(&mut self, time: f64) {
        let Some((net, from, to)) = self.selection.airwire else { return };
        let Some(net_name) = self.history.head().board.net_name(net).map(str::to_string) else { return };
        if self.router_running() {
            self.notice(time, "A route is already running", true);
            return;
        }
        let connection = Connection { net_name, from, to };
        match self.mode {
            SourceMode::Embedded => {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    self.awaiting_route_undo = true;
                    self.spawn_router(time, None, false, Some(connection), Vec::new());
                }
                #[cfg(target_arch = "wasm32")]
                {
                    let _ = connection;
                    self.notice(time, "Routing needs the desktop viewer or a bridge", true);
                }
            }
            SourceMode::Remote => {
                self.awaiting_route_undo = true;
                let Connection { net_name, from, to } = connection;
                let options = Some(self.router.to_options());
                self.send(WsClientMessage::Command(BridgeCommand::RouteConnection { net_name, from, to, options }));
            }
        }
    }

    /// Reroute the selected net, keeping its copper that is still good.
    pub fn route_selected_net(&mut self, time: f64) {
        let Some(net) = self.selection.net else { return };
        let Some(name) = self.history.head().board.net_name(net).map(str::to_string) else { return };
        match self.mode {
            SourceMode::Embedded => {
                #[cfg(not(target_arch = "wasm32"))]
                self.spawn_router(time, Some([net].into()), true, None, Vec::new());
                #[cfg(target_arch = "wasm32")]
                self.notice(time, format!("Routing {name} needs the desktop viewer or a bridge"), true);
            }
            SourceMode::Remote => {
                let mut options = self.router.to_options();
                options.keep_valid_copper = Some(true);
                self.send(WsClientMessage::Command(BridgeCommand::RerouteNets { net_names: vec![name], options: Some(options) }));
            }
        }
    }

    /// Watch the newest event for a "Route connection" stage this viewer
    /// started, and put its copper on the undo stack when it completes.
    pub(crate) fn track_route_undo(&mut self) {
        let Some(env) = self.history.events.last() else { return };
        match &env.event {
            BoardEvent::StageStarted { stage_id, label, .. }
                if self.awaiting_route_undo && label.starts_with(ROUTE_CONNECTION_LABEL) =>
            {
                self.awaiting_route_undo = false;
                let rec = RouteRecord { label: label.clone(), segments: Vec::new(), vias: Vec::new() };
                self.route_capture = Some((stage_id.clone(), rec));
            }
            BoardEvent::SegmentAdded(s) => {
                if let Some((_, r)) = &mut self.route_capture {
                    r.segments.push(s.clone());
                }
            }
            BoardEvent::ViaPlaced(v) => {
                if let Some((_, r)) = &mut self.route_capture {
                    r.vias.push(v.clone());
                }
            }
            BoardEvent::StageCompleted { stage_id, .. }
                if self.route_capture.as_ref().is_some_and(|(id, _)| id == stage_id) =>
            {
                let (_, rec) = self.route_capture.take().expect("checked");
                if !(rec.segments.is_empty() && rec.vias.is_empty()) {
                    self.push_undo(UndoEntry::Route(rec));
                }
            }
            _ => {}
        }
    }

    pub(crate) fn push_undo(&mut self, e: UndoEntry) {
        self.undo.push(e);
        if self.undo.len() > UNDO_LIMIT {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    /// Remove a routed connection's copper; `false` (and a notice) if some
    /// of it is already gone.
    pub(crate) fn undo_route(&mut self, time: f64, rec: &RouteRecord) -> bool {
        let b = &self.history.head().board;
        let all = rec.segments.iter().all(|s| b.segments.contains_key(&s.id)) && rec.vias.iter().all(|v| b.vias.contains_key(&v.id));
        if !all {
            self.notice(time, format!("Undo skipped: some of “{}” is already gone", rec.label), false);
            return false;
        }
        for s in &rec.segments {
            self.emit(time, BoardEvent::SegmentRemoved { segment_id: s.id });
        }
        for v in &rec.vias {
            self.emit(time, BoardEvent::ViaRemoved { via_id: v.id });
        }
        true
    }

    /// Put a routed connection's copper back, with the same IDs.
    pub(crate) fn redo_route(&mut self, time: f64, rec: &RouteRecord) -> bool {
        let b = &self.history.head().board;
        let none = rec.segments.iter().all(|s| !b.segments.contains_key(&s.id)) && rec.vias.iter().all(|v| !b.vias.contains_key(&v.id));
        if !none {
            self.notice(time, format!("Redo skipped: “{}” is partly back already", rec.label), false);
            return false;
        }
        for s in &rec.segments {
            self.emit(time, BoardEvent::SegmentAdded(s.clone()));
        }
        for v in &rec.vias {
            self.emit(time, BoardEvent::ViaPlaced(v.clone()));
        }
        true
    }

    // ----- 12.6 zone refill -------------------------------------------------

    pub fn has_pours(&self) -> bool {
        self.history.head().board.zones.values().any(|z| z.keepout.is_none() && z.net_id != 0)
    }

    fn fill_config(&self) -> FillConfig {
        let cfg = self.router.route_config();
        FillConfig {
            clearance_mm: cfg.clearance_mm,
            edge_clearance_mm: cfg.edge_clearance_mm,
            net_clearance: cfg.net_clearances(&self.history.head().board),
            ..FillConfig::default()
        }
    }

    /// Refill the zones: on the bridge, on a worker thread (native) or
    /// inline (web). `by_hand`: say so when there is nothing to fill.
    pub fn refill_zones(&mut self, time: f64, by_hand: bool) {
        match self.mode {
            SourceMode::Remote => {
                if self.bridge_connected() {
                    let options = Some(self.router.to_options());
                    self.send(WsClientMessage::Command(BridgeCommand::RefillZones { options }));
                }
            }
            SourceMode::Embedded => {
                if !self.has_pours() {
                    if by_hand {
                        self.notice(time, "No zones to refill", false);
                    }
                    return;
                }
                let board = self.history.head().board.clone();
                let cfg = self.fill_config();
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let (tx, rx) = std::sync::mpsc::channel();
                    let ctx = self.egui_ctx.clone();
                    std::thread::spawn(move || {
                        let _ = tx.send(zonefill::refill(&board, &cfg));
                        if let Some(c) = ctx {
                            c.request_repaint();
                        }
                    });
                    self.fill_job = Some(rx);
                }
                #[cfg(target_arch = "wasm32")]
                {
                    let zones = zonefill::refill(&board, &cfg);
                    self.publish(time, EventSource::EmbeddedRouter, BoardEvent::ZonesRefilled { zones });
                }
            }
        }
    }

    pub fn fill_running(&self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        return self.fill_job.is_some();
        #[cfg(target_arch = "wasm32")]
        false
    }

    pub(crate) fn pump_fill(&mut self, time: f64) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(rx) = &self.fill_job else { return };
            match rx.try_recv() {
                Ok(zones) => {
                    self.fill_job = None;
                    self.publish(time, EventSource::EmbeddedRouter, BoardEvent::ZonesRefilled { zones });
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.fill_job = None,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        #[cfg(target_arch = "wasm32")]
        let _ = time;
    }

    // ----- 12.3 pin swaps ---------------------------------------------------

    /// The swap group of a part (created empty on first use).
    pub fn swap_group(&mut self, reference: &str) -> &mut SwapGroup {
        let i = match self.swap_groups.iter().position(|g| g.reference == reference) {
            Some(i) => i,
            None => {
                self.swap_groups.push(SwapGroup { reference: reference.to_string(), pads: String::new() });
                self.swap_groups.len() - 1
            }
        };
        &mut self.swap_groups[i]
    }

    pub fn suggest_swaps(&mut self, time: f64, reference: &str) {
        let spec = self.swap_group(reference).pads.clone();
        let board = &self.history.head().board;
        let Some(fp) = board.footprints.get(reference) else { return };
        let pads = swap_group_pads(fp, &spec);
        if pads.len() < 2 {
            self.notice(time, format!("{reference}: the swap group names fewer than two pads"), true);
            return;
        }
        let swaps = suggest_pin_swaps(board, reference, &pads, 50);
        let n = swaps.len();
        self.pin_swaps = Some((reference.to_string(), swaps));
        let text = if n == 0 { format!("{reference}: no swap shortens the wiring") } else { format!("{reference}: {n} swap(s) suggested") };
        self.notice(time, text, false);
    }

    /// `U201 pad 12 (GPIO7) ⇄ pad 15 (GPIO10): /A3 ⇄ /D5`, one per line.
    pub fn swap_list_text(&self) -> String {
        let Some((r, swaps)) = &self.pin_swaps else { return String::new() };
        let b = &self.history.head().board;
        let pad_label = |num: &str| {
            let f = b.footprints.get(r).and_then(|fp| fp.pads.iter().find(|p| p.pad_number == num)).map(|p| p.pin_function.as_str());
            match f {
                Some(f) if !f.is_empty() => format!("pad {num} ({f})"),
                _ => format!("pad {num}"),
            }
        };
        let net = |n: NetId| match b.net_name(n) {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => "(no net)".to_string(),
        };
        swaps
            .iter()
            .map(|s: &PinSwap| format!("{r} {} ⇄ {}: {} ⇄ {}", pad_label(&s.pad_a), pad_label(&s.pad_b), net(s.net_a), net(s.net_b)))
            .collect::<Vec<_>>()
            .join("\n")
    }

    // ----- 12.4 lengths -----------------------------------------------------

    /// Routed length, vias and unrouted airwire length of every signal net
    /// with pads, at the cursor.
    pub fn length_rows(&mut self) -> Vec<LengthRow> {
        let stats = self.net_stats().clone();
        let unrouted: BTreeMap<NetId, f64> =
            self.history.ratsnest().iter().map(|(n, w)| (*n, w.iter().map(|a| dist(a.from, a.to)).sum())).collect();
        let b = &self.history.state().board;
        stats
            .iter()
            .filter(|(n, s)| **n != 0 && s.pads > 0)
            .map(|(n, s)| LengthRow {
                net: *n,
                name: b.net_name(*n).unwrap_or("").to_string(),
                routed_mm: s.routed_len_mm,
                vias: s.vias,
                unrouted_mm: unrouted.get(n).copied().unwrap_or(0.0),
            })
            .collect()
    }

    // ----- 12.9 measure -----------------------------------------------------

    pub fn toggle_measure(&mut self) {
        self.measure = match self.measure {
            Some(_) => None,
            None => Some(Measure::default()),
        };
    }

    /// A click with the measure tool on: A, then B, then a new A.
    pub fn measure_click(&mut self, p: MeasurePoint) {
        let Some(m) = &mut self.measure else { return };
        *m = match (m.a, m.b) {
            (Some(a), None) => Measure { a: Some(a), b: Some(p) },
            _ => Measure { a: Some(p), b: None },
        };
    }

    /// Edge-to-edge gap of the measured items, when both ends are copper
    /// of different nets.
    pub fn measure_gap(&self) -> Option<f64> {
        let m = self.measure?;
        let (a, b) = (m.a?.item?, m.b?.item?);
        let (na, nb) = (self.item_net(a)?, self.item_net(b)?);
        if na == nb {
            return None;
        }
        let id = |i: SpatialItem| match i {
            SpatialItem::Segment(x) | SpatialItem::Via(x) | SpatialItem::Pad(x) => x,
        };
        pcb_router::drc::item_gap(&self.history.state().board, id(a), id(b))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Persisted;

    fn quiet() -> ViewerState {
        let mut st = ViewerState::new(Persisted::default(), None);
        st.stop_router();
        st
    }

    /// Pump the embedded router until its run has been published.
    fn finish_route(st: &mut ViewerState) {
        st.demo.rate = 1e7;
        let start = std::time::Instant::now();
        let mut t = 10.0;
        while st.live.is_some() {
            t += 0.5;
            st.pump(t);
            assert!(start.elapsed().as_secs() < 120, "route did not finish");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    fn signal_airwire(st: &mut ViewerState) -> (NetId, [f64; 2], [f64; 2]) {
        let names = st.history.head().board.nets.clone();
        let rn = st.history.ratsnest().clone();
        rn.iter()
            .find(|(n, _)| names.get(n).is_some_and(|s| !s.is_empty() && !pcb_core::is_power_net_name(s)))
            .map(|(n, w)| (*n, w[0].from, w[0].to))
            .expect("an open signal net")
    }

    #[test]
    fn a_routed_connection_undoes_and_redoes() {
        let mut st = quiet();
        let before = st.history.head().board.segments.len();
        let (net, a, b) = signal_airwire(&mut st);
        st.selection.airwire = Some((net, a, b));
        st.route_connection(1.0);
        finish_route(&mut st);
        let after: Vec<u64> = st.history.head().board.segments.keys().copied().collect();
        assert!(after.len() > before);
        assert!(st.history.head().board.segments.values().filter(|s| !st.history.state_at(1).board.segments.contains_key(&s.id)).all(|s| s.net_id == net));
        assert!(matches!(st.undo.last(), Some(UndoEntry::Route(r)) if r.label.starts_with(ROUTE_CONNECTION_LABEL)));
        // The airwire is gone from the ratsnest, so the selection forgets it
        // when the canvas next draws; Undo takes the copper out again.
        st.undo(100.0);
        assert_eq!(st.history.head().board.segments.len(), before);
        assert!(matches!(st.redo.last(), Some(UndoEntry::Route(_))));
        st.redo(101.0);
        let again: Vec<u64> = st.history.head().board.segments.keys().copied().collect();
        assert_eq!(again, after, "redo restores the same IDs");
        // Once part of it is gone, undo is skipped and dropped.
        let some = again.iter().find(|id| !st.history.state_at(1).board.segments.contains_key(id)).copied().unwrap();
        st.emit(102.0, BoardEvent::SegmentRemoved { segment_id: some });
        let n = st.undo.len();
        st.undo(103.0);
        assert_eq!(st.undo.len(), n - 1);
        assert!(st.redo.is_empty());
    }

    #[test]
    fn measure_snaps_and_reports_the_gap() {
        let mut st = quiet();
        st.toggle_measure();
        let b = st.history.head().board.clone();
        let pads: Vec<&pcb_core::Pad> = b.pads().filter(|p| p.net_id != 0).collect();
        let (p, q) = pads.iter().flat_map(|p| pads.iter().map(move |q| (*p, *q))).find(|(p, q)| p.net_id != q.net_id).unwrap();
        st.measure_click(MeasurePoint { at: p.position, item: Some(SpatialItem::Pad(p.id)) });
        assert!(st.measure_gap().is_none());
        st.measure_click(MeasurePoint { at: q.position, item: Some(SpatialItem::Pad(q.id)) });
        let gap = st.measure_gap().expect("two nets");
        assert!(gap >= 0.0 && gap < dist(p.position, q.position));
        // A third click starts again.
        st.measure_click(MeasurePoint { at: [0.0, 0.0], item: None });
        assert!(st.measure.is_some_and(|m| m.b.is_none()));
        st.toggle_measure();
        assert!(st.measure.is_none());
    }

    #[test]
    fn lengths_and_groups() {
        let mut st = quiet();
        let rows = st.length_rows();
        assert!(!rows.is_empty());
        assert!(rows.iter().any(|r| r.unrouted_mm > 0.0));
        let g = LengthGroup { name: "D".into(), pattern: "/D*, XIN".into(), max_skew_mm: None };
        assert!(g.matches("/D3") && g.matches("XIN") && !g.matches("/A3"));
    }
}
