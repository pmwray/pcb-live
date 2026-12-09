//! Explain buttons and action buttons in the Inspector (SPEC 14.2–14.7).
//!
//! Code builds a facts packet and its menu of action buttons
//! (`pcb_core::assist`). With the assistant model loaded (14.1), the model
//! picks up to three of the packet's buttons and writes the answer, which
//! streams in; otherwise, and whenever the model fails, the answer is the
//! packet's template. Looking actions run on click; actions that change the
//! board preview first and run as normal viewer actions on **Apply**.

use std::collections::BTreeSet;

use pcb_core::assist::{self, Action, ActionCommand, AssistContext};
use pcb_core::assistant::{self as model, Choice, ModelRequest, ModelResponse, RequestId};
use serde_json::Value;
use pcb_core::{BoardEvent, DrcMarker, EventSource, Footprint, ItemId, NetId, SpatialItem, TrackSegment, Via};

use crate::jobs::RouteJob;
use crate::state::{footprint_box, Focus, Pose, Selection, SourceMode, ViewerState};

/// Answers kept at once: the oldest goes when another target is explained.
const ANSWERS_MAX: usize = 8;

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
    /// Who wrote it: `templates`, or the model's name.
    pub by: String,
    /// The model's request while it is still writing.
    pub job: Option<ModelJob>,
}

/// A model answer in progress, with the template text to fall back to.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelJob {
    pub request_id: RequestId,
    template_text: String,
}

/// A target's facts packet, its menu and its template answer.
struct Facts {
    what: String,
    packet: Value,
    menu: Vec<Action>,
    text: String,
    ids: Vec<String>,
}

fn chosen(menu: &[Action], ids: &[String]) -> Vec<Action> {
    ids.iter().filter_map(|id| menu.iter().find(|a| &a.id == id).cloned()).collect()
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

    fn facts(&self, target: &ExplainTarget) -> Facts {
        let ctx = self.assist_context();
        let b = &self.history.head().board;
        let packet = |v: Result<Value, serde_json::Error>| v.unwrap_or(Value::Null);
        match target {
            ExplainTarget::Drc(m) => {
                let f = assist::drc_facts(b, &ctx, m);
                let t = assist::explain_drc(&f);
                let what = "Explain this design rule check marker: what is wrong, and why.".to_string();
                Facts { what, packet: packet(serde_json::to_value(&f)), menu: f.actions, text: t.text, ids: t.action_ids }
            }
            ExplainTarget::Airwire { net, from, to } => {
                let cfg = self.router.route_config();
                let blockers = pcb_router::blockers::airwire_blockers(b, &cfg, *net, *from, *to);
                let f = assist::airwire_facts(b, &ctx, blockers);
                let t = assist::explain_airwire(&f);
                let what = "Explain why the router could not route this airwire.".to_string();
                Facts { what, packet: packet(serde_json::to_value(&f)), menu: f.actions, text: t.text, ids: t.action_ids }
            }
            ExplainTarget::Part(r) => {
                let swaps = self
                    .swap_groups
                    .iter()
                    .find(|g| g.reference == *r)
                    .and_then(|g| b.footprints.get(r).map(|fp| pcb_core::placement::swap_group_pads(fp, &g.pads)))
                    .unwrap_or_default();
                let what = format!("Review part {r}: what needs attention, most important first.");
                match assist::part_facts(b, &ctx, &self.router.decoupling(), self.part_rules(), r, &swaps) {
                    Some(f) => {
                        let t = assist::explain_part(&f);
                        Facts { what, packet: packet(serde_json::to_value(&f)), menu: f.actions, text: t.text, ids: t.action_ids }
                    }
                    None => Facts { what, packet: Value::Null, menu: Vec::new(), text: format!("{r} is not on the board."), ids: Vec::new() },
                }
            }
        }
    }

    /// Explain `target` (14.5–14.7), replacing its earlier answer; the
    /// answers for other targets stay (at most `ANSWERS_MAX`). The
    /// template answer shows at once; with the model loaded, the model's
    /// text replaces it as it streams in. Code picks the buttons either way:
    /// the default model chose worse than the templates' rules (14.1).
    pub fn explain(&mut self, target: ExplainTarget) {
        self.drop_answer(&target);
        let f = self.facts(&target);
        let seq = self.history.latest_seq();
        let mut answer = Answer { target: target.clone(), seq, text: f.text.clone(), actions: chosen(&f.menu, &f.ids), by: "templates".into(), job: None };
        if let (Some(name), false) = (self.assistant.ready_name(), f.menu.is_empty() && f.packet.is_null()) {
            let picked: Vec<Choice> = answer.actions.iter().map(Choice::from).collect();
            let id = self.assistant.id();
            let messages = model::write_messages(&f.what, &f.packet, &picked, &f.text);
            self.assistant.send(ModelRequest::Write { request_id: id, messages });
            answer.by = name.into();
            answer.text.clear();
            answer.job = Some(ModelJob { request_id: id, template_text: f.text });
        } else if self.assistant.loading() {
            // The model writes it once it has loaded.
            self.assistant.pending = Some(target);
        } else if self.assistant.should_ask() {
            // The first Explain offers the download (14.1); the template
            // answer shows meanwhile.
            self.assistant.asking = true;
            self.assistant.pending = Some(target);
        }
        self.answers.push(answer);
        if self.answers.len() > ANSWERS_MAX {
            let oldest = self.answers[0].target.clone();
            self.drop_answer(&oldest);
        }
    }

    /// **Write with …** on a template answer: load the chosen model, and
    /// have it write this answer when it's ready.
    pub fn write_with_model(&mut self, target: &ExplainTarget) {
        let target = target.clone();
        self.assistant.pending = Some(target.clone());
        if self.assistant.ready() {
            self.explain(target);
        } else {
            self.assistant.load();
        }
    }

    /// Take away `target`'s answer: stop the model working on it, and drop
    /// a preview of one of its buttons.
    fn drop_answer(&mut self, target: &ExplainTarget) {
        let Some(i) = self.answers.iter().position(|a| a.target == *target) else { return };
        let a = self.answers.remove(i);
        if let Some(job) = a.job {
            self.assistant.send(ModelRequest::Cancel { request_id: job.request_id });
        }
        if self.preview.as_ref().is_some_and(|p| a.actions.iter().any(|x| x.id == p.action.id)) {
            self.preview = None;
        }
    }

    pub fn close_answer(&mut self, target: &ExplainTarget) {
        self.drop_answer(target);
    }

    /// Model responses: the load, the device test and the showing answer.
    pub(crate) fn pump_assistant(&mut self, time: f64) {
        for r in self.assistant.poll() {
            if self.assistant.on_load_response(&r) {
                if self.assistant.test.is_some() {
                    self.assistant.run_test(time);
                }
                // The Explain that waited, and the template answers
                // showing: the model writes them now.
                let mut targets: Vec<ExplainTarget> = self.assistant.pending.take().into_iter().collect();
                for a in self.answers.iter().filter(|a| a.job.is_none() && a.by == "templates") {
                    if !targets.contains(&a.target) {
                        targets.push(a.target.clone());
                    }
                }
                for t in targets {
                    self.explain(t);
                }
                self.run_pending_ask();
                self.run_pending_draft();
                self.run_pending_place(time);
                continue;
            }
            if matches!(self.assistant.state, crate::assistant::ModelState::Unavailable(_) | crate::assistant::ModelState::Failed(_)) {
                self.assistant.pending = None;
                self.drop_pending_ask();
                self.drop_pending_draft();
                self.drop_pending_place(time);
            }
            if self.assistant.on_test_response(&r, time) || self.on_ask_response(&r) || self.on_draft_response(&r) || self.on_place_response(&r, time) {
                continue;
            }
            self.on_answer_response(r);
        }
    }

    fn on_answer_response(&mut self, r: ModelResponse) {
        let id = match &r {
            ModelResponse::Token { request_id, .. } | ModelResponse::Done { request_id } => *request_id,
            ModelResponse::Error { request_id: Some(request_id), .. } => *request_id,
            _ => return,
        };
        let Some(a) = self.answers.iter_mut().find(|a| a.job.as_ref().is_some_and(|j| j.request_id == id)) else { return };
        let Some(job) = a.job.as_mut() else { return };
        match r {
            ModelResponse::Token { request_id, text } if request_id == id => a.text.push_str(&text),
            ModelResponse::Done { request_id } if request_id == id => {
                a.text = a.text.trim().to_string();
                if a.text.is_empty() {
                    a.text.clone_from(&job.template_text);
                    a.by = format!("templates ({} gave no answer)", a.by);
                }
                a.job = None;
            }
            ModelResponse::Error { request_id: Some(request_id), message } if request_id == id => {
                a.text.clone_from(&job.template_text);
                a.by = format!("templates (the model failed: {message})");
                a.job = None;
            }
            _ => {}
        }
    }

    /// The answer for `target`, if it has one.
    pub fn answer_for(&self, target: &ExplainTarget) -> Option<&Answer> {
        self.answers.iter().find(|a| a.target == *target)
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
pub(crate) mod tests {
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
        let a = st.answers.last().cloned().unwrap();
        assert!(!a.text.is_empty() && !a.actions.is_empty());
        for act in &a.actions {
            st.run_action(1.0, act);
        }
        let r = b.footprints.keys().next().unwrap().clone();
        st.explain(ExplainTarget::Part(r.clone()));
        let a = st.answers.last().cloned().unwrap();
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

    pub(crate) fn with_fake_model() -> (ViewerState, std::rc::Rc<std::cell::RefCell<crate::assistant::fake::Script>>) {
        let mut st = quiet();
        let script = std::rc::Rc::new(std::cell::RefCell::new(crate::assistant::fake::Script::default()));
        st.assistant = crate::assistant::Assistant::new(Box::new(crate::assistant::fake::FakeModel(script.clone())), None);
        (st, script)
    }

    pub(crate) fn reply(script: &std::rc::Rc<std::cell::RefCell<crate::assistant::fake::Script>>, r: ModelResponse) {
        script.borrow_mut().replies.push_back(r);
    }

    pub(crate) fn last_id(script: &std::rc::Rc<std::cell::RefCell<crate::assistant::fake::Script>>) -> RequestId {
        match script.borrow().sent.last() {
            Some(ModelRequest::Decide { request_id, .. } | ModelRequest::Write { request_id, .. }) => *request_id,
            other => panic!("expected a model request, got {other:?}"),
        }
    }

    #[test]
    fn the_first_explain_offers_the_download_and_the_answer_runs_once_loaded() {
        let (mut st, script) = with_fake_model();
        let r = st.history.head().board.footprints.keys().next().unwrap().clone();
        st.explain(ExplainTarget::Part(r.clone()));
        // Templates meanwhile, and the prompt is up.
        assert_eq!(st.answers.last().unwrap().by, "templates");
        assert!(st.assistant.asking);
        st.assistant.load();
        assert!(matches!(script.borrow().sent.last(), Some(ModelRequest::Load { .. })));
        reply(&script, ModelResponse::LoadProgress { progress: 0.5, text: "half".into() });
        st.pump_assistant(1.0);
        assert!(st.assistant.loading());
        let model_id = st.assistant.model_id.clone();
        reply(&script, ModelResponse::Loaded { model_id, load_ms: 1200.0 });
        st.pump_assistant(2.0);
        assert!(st.assistant.ready());
        // The pending Explain ran again, now through the model.
        let a = st.answers.last().cloned().unwrap();
        assert_eq!(a.by, st.assistant.info().name);
        assert!(a.job.is_some());
        assert!(matches!(script.borrow().sent.last(), Some(ModelRequest::Write { .. })));
    }

    #[test]
    fn code_picks_the_buttons_and_the_models_answer_streams_in() {
        let (mut st, script) = with_fake_model();
        st.assistant.load();
        let model_id = st.assistant.model_id.clone();
        reply(&script, ModelResponse::Loaded { model_id, load_ms: 10.0 });
        st.pump_assistant(0.0);
        let r = st.history.head().board.footprints.keys().next().unwrap().clone();
        let template = st.facts(&ExplainTarget::Part(r.clone()));
        st.explain(ExplainTarget::Part(r.clone()));
        // The template's buttons show at once; the model only writes.
        let a = st.answers.last().cloned().unwrap();
        assert_eq!(a.actions.iter().map(|x| x.id.clone()).collect::<Vec<_>>(), template.ids);
        assert!(a.text.is_empty());
        let write = last_id(&script);
        let Some(ModelRequest::Write { messages, .. }) = script.borrow().sent.last().cloned() else { panic!() };
        for b in &a.actions {
            assert!(messages[1].content.contains(&b.label), "{}", b.label);
        }
        reply(&script, ModelResponse::Token { request_id: write, text: format!("{r} looks ") });
        reply(&script, ModelResponse::Token { request_id: write, text: "fine.".into() });
        // A stray token from another request is ignored.
        reply(&script, ModelResponse::Token { request_id: 999, text: "nope".into() });
        reply(&script, ModelResponse::Done { request_id: write });
        st.pump_assistant(2.0);
        let a = st.answers.last().cloned().unwrap();
        assert_eq!(a.text, format!("{r} looks fine."));
        assert!(a.job.is_none());
        // A new Explain cancels nothing now, but replaces the answer.
        st.explain(ExplainTarget::Part(r.clone()));
        assert_eq!(st.answers.len(), 1);
        let id = last_id(&script);
        st.close_answer(&ExplainTarget::Part(r));
        assert!(matches!(script.borrow().sent.last(), Some(ModelRequest::Cancel { request_id }) if *request_id == id));
    }

    #[test]
    fn a_model_error_falls_back_to_the_template() {
        let (mut st, script) = with_fake_model();
        st.assistant.load();
        let model_id = st.assistant.model_id.clone();
        reply(&script, ModelResponse::Loaded { model_id, load_ms: 10.0 });
        st.pump_assistant(0.0);
        let r = st.history.head().board.footprints.keys().next().unwrap().clone();
        let template = st.facts(&ExplainTarget::Part(r.clone()));
        st.explain(ExplainTarget::Part(r));
        let id = last_id(&script);
        reply(&script, ModelResponse::Error { request_id: Some(id), message: "out of memory".into() });
        st.pump_assistant(1.0);
        let a = st.answers.last().cloned().unwrap();
        assert_eq!(a.text, template.text);
        assert!(a.by.starts_with("templates (the model failed"));
        assert_eq!(a.actions.len(), template.ids.len());
    }

    #[test]
    fn without_a_model_answers_stay_templates_and_the_test_times_an_answer() {
        // The desktop build: Load answers Unavailable.
        let mut st = quiet();
        let r = st.history.head().board.footprints.keys().next().unwrap().clone();
        st.explain(ExplainTarget::Part(r.clone()));
        st.assistant.load();
        st.pump_assistant(1.0);
        assert!(matches!(st.assistant.state, crate::assistant::ModelState::Unavailable(_)));
        assert!(st.assistant.pending.is_none());
        st.explain(ExplainTarget::Part(r));
        assert_eq!(st.answers.last().unwrap().by, "templates");
        assert!(!st.assistant.asking);

        let (mut st, script) = with_fake_model();
        st.assistant.start_test(0.0);
        let model_id = st.assistant.model_id.clone();
        reply(&script, ModelResponse::Loaded { model_id, load_ms: 3000.0 });
        st.pump_assistant(5.0);
        let id = last_id(&script);
        for _ in 0..20 {
            reply(&script, ModelResponse::Token { request_id: id, text: "ab".into() });
        }
        reply(&script, ModelResponse::Done { request_id: id });
        st.pump_assistant(7.0);
        let t = st.assistant.test.clone().unwrap();
        assert_eq!((t.load_ms, t.tokens, t.answer_s), (Some(3000.0), 20, Some(2.0)));
        assert!(t.describe().contains("10.0 tokens/s"), "{}", t.describe());
    }

    fn load(st: &mut ViewerState, script: &std::rc::Rc<std::cell::RefCell<crate::assistant::fake::Script>>, t: f64) {
        st.assistant.load();
        let model_id = st.assistant.model_id.clone();
        reply(script, ModelResponse::Loaded { model_id, load_ms: 10.0 });
        st.pump_assistant(t);
    }

    #[test]
    fn choosing_another_model_offers_it_and_explain_uses_it_once_loaded() {
        let (mut st, script) = with_fake_model();
        load(&mut st, &script, 0.0);
        let other = pcb_core::assistant::MODELS.iter().find(|m| m.id != st.assistant.model_id).unwrap();
        st.assistant.choose(other.id);
        let r = st.history.head().board.footprints.keys().next().unwrap().clone();
        st.explain(ExplainTarget::Part(r.clone()));
        // The loaded model isn't the chosen one: templates, and the offer is up.
        assert_eq!(st.answers.last().unwrap().by, "templates");
        assert!(st.assistant.asking);
        load(&mut st, &script, 1.0);
        let a = st.answers.last().unwrap();
        assert_eq!(a.by, other.name);
        assert!(a.job.is_some());
    }

    #[test]
    fn an_explain_while_loading_runs_once_the_model_is_ready() {
        let (mut st, script) = with_fake_model();
        st.assistant.load();
        let r = st.history.head().board.footprints.keys().next().unwrap().clone();
        st.explain(ExplainTarget::Part(r));
        assert_eq!(st.answers.last().unwrap().by, "templates");
        let model_id = st.assistant.model_id.clone();
        reply(&script, ModelResponse::Loaded { model_id, load_ms: 10.0 });
        st.pump_assistant(1.0);
        assert!(st.answers.last().unwrap().job.is_some());
        assert!(matches!(script.borrow().sent.last(), Some(ModelRequest::Write { .. })));
    }

    #[test]
    fn after_not_now_write_with_the_model_loads_it_and_rewrites_the_answer() {
        let (mut st, script) = with_fake_model();
        let r = st.history.head().board.footprints.keys().next().unwrap().clone();
        st.explain(ExplainTarget::Part(r.clone()));
        st.assistant.not_now();
        st.explain(ExplainTarget::Part(r.clone()));
        assert!(!st.assistant.asking, "Not now holds for Explain");
        assert!(st.assistant.can_load());
        st.write_with_model(&ExplainTarget::Part(r));
        assert!(st.assistant.loading());
        let model_id = st.assistant.model_id.clone();
        reply(&script, ModelResponse::Loaded { model_id, load_ms: 10.0 });
        st.pump_assistant(1.0);
        assert!(st.answers.last().unwrap().job.is_some());
    }

    #[test]
    fn explaining_one_target_keeps_the_others_answer() {
        let (mut st, script) = with_fake_model();
        load(&mut st, &script, 0.0);
        let b = st.history.head().board.clone();
        let mut refs = b.footprints.keys().cloned();
        let (r1, r2) = (refs.next().unwrap(), refs.next().unwrap());
        let (t1, t2) = (ExplainTarget::Part(r1), ExplainTarget::Part(r2));
        st.explain(t1.clone());
        let id1 = last_id(&script);
        st.explain(t2.clone());
        let id2 = last_id(&script);
        // Both answers stream in, each into its own.
        reply(&script, ModelResponse::Token { request_id: id2, text: "Two.".into() });
        reply(&script, ModelResponse::Token { request_id: id1, text: "One.".into() });
        reply(&script, ModelResponse::Done { request_id: id1 });
        reply(&script, ModelResponse::Done { request_id: id2 });
        st.pump_assistant(1.0);
        assert_eq!(st.answer_for(&t1).unwrap().text, "One.");
        assert_eq!(st.answer_for(&t2).unwrap().text, "Two.");
        // Explain again and close touch only their own.
        st.explain(t1.clone());
        assert_eq!(st.answer_for(&t2).unwrap().text, "Two.");
        st.close_answer(&t1);
        assert!(st.answer_for(&t1).is_none());
        assert_eq!(st.answers.len(), 1);
    }
}
