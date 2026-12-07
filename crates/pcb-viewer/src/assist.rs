//! Explain buttons and action buttons in the Inspector (SPEC 14.2–14.7).
//!
//! Code builds a facts packet and its menu of action buttons
//! (`pcb_core::assist`); the answer is the packet's template until the
//! model worker (14.1) is added. Looking actions run on click; actions that
//! change the board preview first and run as normal viewer actions on
//! **Apply**.

use std::collections::BTreeSet;

use pcb_core::assist::{self, Action, ActionCommand, AssistContext};
use pcb_core::{BoardEvent, DrcMarker, EventSource, Footprint, ItemId, NetId, SpatialItem, TrackSegment, Via};

use crate::jobs::RouteJob;
use crate::state::{footprint_box, Focus, Pose, Selection, SourceMode, ViewerState};

/// What an Explain button was pressed on.
#[derive(Clone, Debug, PartialEq)]
pub enum ExplainTarget {
    Drc(DrcMarker),
    Airwire { net: NetId, from: [f64; 2], to: [f64; 2] },
    Part(String),
}

/// One answer, shown in the Inspector under its button.
#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    pub target: ExplainTarget,
    /// Head seq it was written at; the board has changed since if the
    /// head is newer (14.2).
    pub seq: u64,
    pub text: String,
    /// The chosen action buttons, in order (at most three).
    pub actions: Vec<Action>,
    /// Who wrote it: `templates` until a model is loaded.
    pub by: String,
}

/// What a board-changing action would do, before Apply.
pub enum PreviewKind {
    /// A dry run of the router: its copper, drawn dashed.
    Route { job: Option<RouteJob>, segments: Vec<TrackSegment>, vias: Vec<Via>, failed: bool },
    /// The parts where they would land, as violet ghosts.
    Move { ghosts: Vec<Footprint> },
    /// The copper a rip-up removes, dimmed.
    Dim { segments: BTreeSet<ItemId>, vias: BTreeSet<ItemId> },
    /// Nothing to draw (a zone refill).
    Note,
}

pub struct Preview {
    pub action: Action,
    pub kind: PreviewKind,
    /// Head seq when it was made; a newer head cancels it.
    pub seq: u64,
}

impl Preview {
    pub fn route_running(&self) -> bool {
        matches!(&self.kind, PreviewKind::Route { job: Some(_), .. })
    }

    /// One line on what Apply will do.
    pub fn summary(&self) -> String {
        match &self.kind {
            PreviewKind::Route { job: Some(_), .. } => "Trying the route…".into(),
            PreviewKind::Route { failed: true, .. } => "The router finds no way through; Apply would leave it unrouted.".into(),
            PreviewKind::Route { segments, vias, .. } => {
                let mm: f64 = segments.iter().map(|s| pcb_core::geometry::dist(s.start, s.end)).sum();
                format!("{} track(s), {mm:.1} mm, {} via(s)", segments.len(), vias.len())
            }
            PreviewKind::Move { ghosts } => {
                let refs: Vec<&str> = ghosts.iter().map(|f| f.reference.as_str()).collect();
                format!("Moves {}", refs.join(", "))
            }
            PreviewKind::Dim { segments, vias } => format!("Removes {} track(s) and {} via(s)", segments.len(), vias.len()),
            PreviewKind::Note => self.action.label.clone(),
        }
    }
}

impl ViewerState {
    /// The head board came from KiCad (14.4): `BoardLoaded` with source
    /// `KiCad10Ipc`.
    pub fn kicad_linked(&self) -> bool {
        let head = self.history.head();
        head.meta.loaded_seq.and_then(|s| self.history.event(s)).is_some_and(|e| e.source == EventSource::KiCad10Ipc)
    }

    pub fn assist_context(&self) -> AssistContext {
        AssistContext {
            net_classes: self.router.net_classes.clone(),
            default_clearance_mm: self.router.clearance_mm,
            kicad_linked: self.kicad_linked(),
        }
    }

    /// Whether the last route of `net` left it unrouted: the router's
    /// `…:unrouted:<net>` annotation is still up.
    pub fn net_route_failed(&self, net: NetId) -> bool {
        let b = &self.history.head().board;
        let Some(name) = b.net_name(net) else { return false };
        let suffix = format!(":unrouted:{name}");
        self.history.head().meta.annotations.keys().any(|k| k.ends_with(&suffix))
    }

    /// Explain `target` (14.5–14.7), replacing any earlier answer.
    pub fn explain(&mut self, target: ExplainTarget) {
        self.preview = None;
        let ctx = self.assist_context();
        let b = &self.history.head().board;
        let (text, actions, chosen) = match &target {
            ExplainTarget::Drc(m) => {
                let f = assist::drc_facts(b, &ctx, m);
                let t = assist::explain_drc(&f);
                (t.text, f.actions, t.action_ids)
            }
            ExplainTarget::Airwire { net, from, to } => {
                let cfg = self.router.route_config();
                let blockers = pcb_router::blockers::airwire_blockers(b, &cfg, *net, *from, *to);
                let f = assist::airwire_facts(b, &ctx, blockers);
                let t = assist::explain_airwire(&f);
                (t.text, f.actions, t.action_ids)
            }
            ExplainTarget::Part(r) => {
                let swaps = self
                    .swap_groups
                    .iter()
                    .find(|g| g.reference == *r)
                    .and_then(|g| b.footprints.get(r).map(|fp| pcb_core::placement::swap_group_pads(fp, &g.pads)))
                    .unwrap_or_default();
                match assist::part_facts(b, &ctx, &self.router.decoupling(), r, &swaps) {
                    Some(f) => {
                        let t = assist::explain_part(&f);
                        (t.text, f.actions, t.action_ids)
                    }
                    None => (format!("{r} is not on the board."), Vec::new(), Vec::new()),
                }
            }
        };
        let actions = chosen.iter().filter_map(|id| actions.iter().find(|a| &a.id == id).cloned()).collect();
        self.answer = Some(Answer { target, seq: self.history.latest_seq(), text, actions, by: "templates".into() });
    }

    /// The answer for `target`, if it is the one showing.
    pub fn answer_for(&self, target: &ExplainTarget) -> Option<&Answer> {
        self.answer.as_ref().filter(|a| a.target == *target)
    }

    pub fn answer_out_of_date(&self, a: &Answer) -> bool {
        self.history.latest_seq() != a.seq
    }

    /// Run an action button: looking actions now, the others as a preview.
    pub fn run_action(&mut self, time: f64, action: &Action) {
        if action.command.is_looking() {
            self.look(&action.command);
            return;
        }
        if !self.can_move_parts() {
            self.notice(time, "Changes need the live board: follow live first", true);
            return;
        }
        if self.router_running() {
            self.notice(time, "Wait for the running route to finish", true);
            return;
        }
        let seq = self.history.latest_seq();
        let b = self.history.head().board.clone();
        let kind = match &action.command {
            ActionCommand::RouteConnection { net_name, from, to } => {
                let cfg = pcb_router::RouteConfig {
                    stage_id: format!("assist-preview-{seq}"),
                    label: "Preview".into(),
                    connection: Some(pcb_core::Connection { net_name: net_name.clone(), from: *from, to: *to }),
                    ..self.router.route_config()
                };
                let control = pcb_router::RouterControl::new();
                match RouteJob::start(b, cfg, &control, self.egui_ctx.clone()) {
                    Ok(job) => PreviewKind::Route { job: Some(job), segments: Vec::new(), vias: Vec::new(), failed: false },
                    Err(e) => {
                        self.notice(time, format!("The preview could not start: {e}"), true);
                        return;
                    }
                }
            }
            ActionCommand::MoveFootprint { reference, position, rotation_deg, layer } => {
                let (moves, _) = self.with_followers(vec![(reference.clone(), Pose { position: *position, rotation_deg: *rotation_deg, layer: *layer })]);
                let ghosts = moves
                    .into_iter()
                    .filter_map(|(r, p)| b.footprints.get(&r).map(|f| crate::state::placed(f, p.position, p.rotation_deg, p.layer)))
                    .collect();
                PreviewKind::Move { ghosts }
            }
            ActionCommand::RipUpNets { net_names } | ActionCommand::RerouteNets { net_names } => {
                let nets: BTreeSet<NetId> = net_names.iter().filter_map(|n| b.net_id(n)).collect();
                PreviewKind::Dim {
                    segments: b.segments.values().filter(|s| nets.contains(&s.net_id) && !s.locked).map(|s| s.id).collect(),
                    vias: b.vias.values().filter(|v| nets.contains(&v.net_id) && !v.locked).map(|v| v.id).collect(),
                }
            }
            ActionCommand::RefillZones => PreviewKind::Note,
            _ => return,
        };
        self.preview = Some(Preview { action: action.clone(), kind, seq });
    }

    /// Select, centre or highlight (14.4: looking actions run on click).
    pub fn look(&mut self, c: &ActionCommand) {
        let b = &self.history.head().board;
        match c {
            ActionCommand::SelectPart { reference } => {
                if let Some(fp) = b.footprints.get(reference) {
                    let (lo, hi) = footprint_box(fp);
                    self.focus = Some(Focus { lo, hi, keep_zoom: true });
                    self.select_part(reference);
                }
            }
            ActionCommand::SelectItem { item } => {
                let hit = if let Some(s) = b.segments.get(item) {
                    Some((SpatialItem::Segment(*item), s.net_id, s.start, s.end))
                } else if let Some(v) = b.vias.get(item) {
                    Some((SpatialItem::Via(*item), v.net_id, v.position, v.position))
                } else {
                    b.pads().find(|p| p.id == *item).map(|p| (SpatialItem::Pad(*item), p.net_id, p.position, p.position))
                };
                if let Some((it, net, a, z)) = hit {
                    let lo = [a[0].min(z[0]) - 1.0, a[1].min(z[1]) - 1.0];
                    let hi = [a[0].max(z[0]) + 1.0, a[1].max(z[1]) + 1.0];
                    self.focus = Some(Focus { lo, hi, keep_zoom: true });
                    self.selection = Selection { item: Some(it), net: (net != 0).then_some(net), ..Selection::default() };
                }
            }
            ActionCommand::Centre { at } => {
                self.focus = Some(Focus { lo: [at[0] - 1.0, at[1] - 1.0], hi: [at[0] + 1.0, at[1] + 1.0], keep_zoom: true });
            }
            ActionCommand::HighlightNet { net_name } => {
                if let Some(n) = b.net_id(net_name) {
                    self.selection = Selection { net: Some(n), ..Selection::default() };
                }
            }
            _ => {}
        }
    }

    /// Take the dry run's copper; drop a preview the board has moved past.
    pub(crate) fn pump_preview(&mut self) {
        let latest = self.history.latest_seq();
        if self.preview.as_ref().is_some_and(|p| p.seq != latest) {
            self.preview = None;
            return;
        }
        let Some(Preview { kind: PreviewKind::Route { job, segments, vias, failed }, .. }) = self.preview.as_mut() else { return };
        let Some(j) = job.as_mut() else { return };
        while let Some(e) = j.try_recv() {
            match e {
                BoardEvent::SegmentAdded(s) => segments.push(s),
                BoardEvent::ViaPlaced(v) => vias.push(v),
                BoardEvent::StageCompleted { unrouted_nets, .. } => *failed = unrouted_nets > 0,
                _ => {}
            }
        }
        if j.is_finished() {
            *failed |= j.failure().is_some();
            *job = None;
        }
    }

    /// Run the previewed action as a normal viewer action (14.4).
    pub fn apply_preview(&mut self, time: f64) {
        let Some(p) = self.preview.take() else { return };
        if p.route_running() {
            self.preview = Some(p);
            return;
        }
        let b = &self.history.head().board;
        match p.action.command {
            ActionCommand::RouteConnection { net_name, from, to } => {
                if let Some(net) = b.net_id(&net_name) {
                    self.selection.airwire = Some((net, from, to));
                    self.route_connection(time);
                }
            }
            ActionCommand::MoveFootprint { reference, position, rotation_deg, layer } => {
                self.move_footprint(time, &reference, position, rotation_deg, layer);
            }
            ActionCommand::RerouteNets { net_names } => self.reroute_nets(time, net_names),
            ActionCommand::RipUpNets { net_names } => {
                for name in net_names {
                    let Some(net) = self.history.head().board.net_id(&name) else { continue };
                    match self.mode {
                        SourceMode::Embedded => {
                            self.publish(time, EventSource::EmbeddedRouter, BoardEvent::NetRippedUp { net_id: net, net_name: name })
                        }
                        SourceMode::Remote => {
                            self.send(pcb_core::WsClientMessage::Command(pcb_core::BridgeCommand::RipUpNets { net_names: vec![name] }))
                        }
                    }
                }
            }
            ActionCommand::RefillZones => self.refill_zones(time, true),
            _ => {}
        }
    }

    pub fn cancel_preview(&mut self) {
        self.preview = None;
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

    #[test]
    fn every_demo_drc_marker_and_part_gets_a_template_answer_with_working_buttons() {
        let mut st = quiet();
        let b = st.history.head().board.clone();
        let marker = DrcMarker {
            kind: pcb_core::DrcKind::Edge,
            a: b.pads().next().unwrap().id,
            b: None,
            layer: pcb_core::LayerId::FCu,
            at: [1.0, 1.0],
            gap_mm: 0.1,
            required_mm: 0.3,
            detail: None,
        };
        st.explain(ExplainTarget::Drc(marker));
        let a = st.answer.clone().unwrap();
        assert!(!a.text.is_empty() && !a.actions.is_empty());
        for act in &a.actions {
            st.run_action(1.0, act);
        }
        let r = b.footprints.keys().next().unwrap().clone();
        st.explain(ExplainTarget::Part(r.clone()));
        let a = st.answer.clone().unwrap();
        assert_eq!(a.by, "templates");
        assert!(a.actions.iter().any(|x| x.id == format!("select:{r}")));
        let select = a.actions.iter().find(|x| x.id == format!("select:{r}")).unwrap().clone();
        st.run_action(1.0, &select);
        assert_eq!(st.selection.footprint.as_deref(), Some(r.as_str()));
        assert!(st.focus.is_some());
    }

    #[test]
    fn a_move_previews_then_applies_and_cancel_drops_it() {
        let mut st = quiet();
        st.allow_overlaps = true;
        let fp = st.history.head().board.footprints.values().next().unwrap().clone();
        let to = [fp.position[0] + 0.5, fp.position[1]];
        let action = Action {
            id: "move".into(),
            label: "Move".into(),
            command: ActionCommand::MoveFootprint { reference: fp.reference.clone(), position: to, rotation_deg: fp.rotation_deg, layer: fp.layer },
        };
        st.run_action(1.0, &action);
        assert!(matches!(st.preview.as_ref().map(|p| &p.kind), Some(PreviewKind::Move { .. })));
        st.cancel_preview();
        assert_eq!(st.history.head().board.footprints[&fp.reference].position, fp.position);
        st.run_action(1.0, &action);
        st.apply_preview(2.0);
        st.stop_router();
        assert_eq!(st.history.head().board.footprints[&fp.reference].position, to);
        assert!(st.can_undo(), "an undo entry");
    }

    #[test]
    fn a_rip_up_preview_dims_the_nets_copper_and_goes_stale() {
        let mut st = quiet();
        // Route the demo first so there is copper.
        let b = st.history.head().board.clone();
        let mut s = pcb_router::RouteSession::new(&b, st.router.route_config());
        while !s.is_finished() {
            s.advance(0, &mut |e: BoardEvent| st.publish(0.5, EventSource::EmbeddedRouter, e));
        }
        let seg = st.history.head().board.segments.values().next().cloned().unwrap();
        let name = st.history.head().board.net_name(seg.net_id).unwrap().to_string();
        let action = Action { id: "r".into(), label: "r".into(), command: ActionCommand::RipUpNets { net_names: vec![name] } };
        st.run_action(1.0, &action);
        let Some(PreviewKind::Dim { segments, .. }) = st.preview.as_ref().map(|p| &p.kind) else { panic!() };
        assert!(segments.contains(&seg.id));
        // Any new event makes the preview stale.
        st.publish(2.0, EventSource::DemoGenerator, BoardEvent::AnnotationCleared { id: None });
        st.pump_preview();
        assert!(st.preview.is_none());
    }
}
