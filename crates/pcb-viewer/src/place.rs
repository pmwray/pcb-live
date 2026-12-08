//! Placement proposals in the viewer (SPEC 14.9): the request, the
//! candidate search on the task worker, the goal, and the suggestions.
//!
//! Code finds and checks every candidate. The model reads the goal once
//! per run and names the kind of spot it asks for; code ranks each part's
//! candidates by that and writes the reasons. An empty goal, or no model,
//! ranks by score.

use pcb_core::assistant::place::{self, Goal};
use pcb_core::assistant::{ModelRequest, ModelResponse, RequestId};
use pcb_core::placement::propose::{PartProposal, ProposeRequest};
use pcb_core::BoardEvent;

use crate::jobs::{Poll, Task};
use crate::state::ViewerState;

/// Prefix of the suggestion ids the assistant publishes.
const ID_PREFIX: &str = "assist";

const BY_SCORE: &str = "Ranked by score: reading the goal needs the assistant model.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaceStage {
    /// Searching, reading the goal, or both.
    Working,
    WaitingForModel,
    Done,
    Failed,
}

/// The goal, as far as it has been read.
#[derive(Debug, Clone, PartialEq)]
pub enum GoalState {
    Reading(RequestId),
    WaitingForModel,
    Read(Goal),
}

/// What one part got.
#[derive(Debug, Clone, PartialEq)]
pub struct PartOutcome {
    pub reference: String,
    /// Suggestion ids published, best first.
    pub suggestions: Vec<String>,
    /// Why there are none.
    pub note: Option<String>,
}

/// One run: Find worst, or the selected parts.
pub struct Placing {
    pub run: u32,
    pub goal: String,
    pub find_worst: bool,
    pub stage: PlaceStage,
    pub status: String,
    task: Option<Task<Vec<PartProposal>>>,
    proposals: Option<Vec<PartProposal>>,
    pub goal_state: GoalState,
    /// How the goal was read: by which model, or a note on why not.
    pub read_by: String,
    pub outcomes: Vec<PartOutcome>,
}

impl Placing {
    pub fn working(&self) -> bool {
        matches!(self.stage, PlaceStage::Working | PlaceStage::WaitingForModel)
    }
}

#[derive(Default)]
pub struct PlaceState {
    /// The goal box in the Assistant tab.
    pub goal: String,
    pub placing: Option<Placing>,
    runs: u32,
}

/// How code ranks for a goal, in words: "ranked by closeness to J202".
fn goal_words(g: &Goal) -> String {
    match g {
        Goal::Near { part } => format!("closeness to {part}"),
        Goal::Side { side } => format!("staying on the {side} side"),
        Goal::NoTurn => "keeping its rotation and side".into(),
        Goal::ShortMove => "the smallest move".into(),
        Goal::Score => "the best score".into(),
    }
}

impl ViewerState {
    /// Start proposals for the selected parts, or for Find worst.
    pub fn start_placing(&mut self, time: f64, find_worst: bool) {
        if !self.can_move_parts() {
            self.notice(time, "Parts can't be moved here now.", true);
            return;
        }
        let refs = if find_worst {
            None
        } else {
            let sel: Vec<String> = self.selected_parts().into_iter().collect();
            if sel.is_empty() {
                self.notice(time, "Select one or more parts first, or use Find worst.", true);
                return;
            }
            Some(sel)
        };
        self.cancel_placing(time);
        self.place.runs += 1;
        let request = ProposeRequest {
            refs: refs.clone(),
            decoupling: self.router.decoupling(),
            with_companions: self.move_companions,
            config: Default::default(),
        };
        let task = crate::jobs::propose(self.history.head().board.clone(), request, self.egui_ctx.clone());
        let goal = self.place.goal.trim().to_string();
        self.place.placing = Some(Placing {
            run: self.place.runs,
            goal: goal.clone(),
            find_worst,
            stage: PlaceStage::Working,
            status: if find_worst { "Finding the parts that cost the most…".into() } else { "Searching for better spots…".into() },
            task: Some(task),
            proposals: None,
            goal_state: GoalState::Read(Goal::Score),
            read_by: String::new(),
            outcomes: Vec::new(),
        });
        if !goal.is_empty() {
            self.read_goal();
        }
    }

    /// Ask the model what the goal asks for, or wait for it, or rank by
    /// score without it.
    fn read_goal(&mut self) {
        let Some(p) = self.place.placing.as_ref() else { return };
        let parts = match &p.proposals {
            Some(ps) => ps.iter().map(|q| q.reference.clone()).collect(),
            None if p.find_worst => vec!["the five worst-placed parts".to_string()],
            None => self.selected_parts().into_iter().collect(),
        };
        let messages = place::goal_messages(&p.goal, &parts);
        let state = if let Some(name) = self.assistant.ready_name() {
            let id = self.assistant.id();
            self.assistant.send(ModelRequest::Decide { request_id: id, messages, schema: place::goal_schema(), max: 1 });
            if let Some(p) = self.place.placing.as_mut() {
                p.read_by = format!("Goal read by {name}");
            }
            GoalState::Reading(id)
        } else if self.assistant.loading() || self.assistant.should_ask() {
            self.assistant.asking = !self.assistant.loading();
            GoalState::WaitingForModel
        } else {
            if let Some(p) = self.place.placing.as_mut() {
                p.read_by = BY_SCORE.into();
            }
            GoalState::Read(Goal::Score)
        };
        if let Some(p) = self.place.placing.as_mut() {
            p.goal_state = state;
        }
        self.settle_placing();
    }

    /// Stop a run; its pending suggestions are rejected.
    pub fn cancel_placing(&mut self, time: f64) {
        let Some(p) = self.place.placing.take() else { return };
        if let GoalState::Reading(id) = p.goal_state {
            self.assistant.send(ModelRequest::Cancel { request_id: id });
        }
        let prefix = format!("{ID_PREFIX}{}-", p.run);
        let mine: Vec<String> = self.pending_suggestions().into_iter().map(|s| s.id).filter(|id| id.starts_with(&prefix)).collect();
        for id in mine {
            self.emit(time, BoardEvent::PlacementSuggestionResolved { id, accepted: false });
        }
    }

    /// Close a finished run, keeping its suggestions.
    pub fn close_placing(&mut self) {
        if self.place.placing.as_ref().is_some_and(|p| !p.working()) {
            self.place.placing = None;
        }
    }

    pub(crate) fn pump_place(&mut self, time: f64) {
        let Some(p) = self.place.placing.as_mut() else { return };
        let Some(task) = p.task.as_mut() else { return };
        match task.poll() {
            Poll::Pending => return,
            Poll::Failed(e) => {
                p.task = None;
                p.stage = PlaceStage::Failed;
                p.status = format!("The search failed: {e}");
                return;
            }
            Poll::Ready(proposals) => {
                p.task = None;
                p.proposals = Some(proposals);
            }
        }
        self.publish_placing(time);
    }

    /// The status while the search and the goal are under way.
    fn settle_placing(&mut self) {
        let Some(p) = self.place.placing.as_mut() else { return };
        match (&p.goal_state, p.proposals.is_some()) {
            (GoalState::WaitingForModel, _) => {
                p.stage = PlaceStage::WaitingForModel;
                p.status = "Waiting for the assistant model to read the goal…".into();
            }
            (GoalState::Reading(_), true) => {
                p.stage = PlaceStage::Working;
                p.status = "Spots found; reading the goal…".into();
            }
            _ => {}
        }
    }

    /// Once the spots are found and the goal is read: rank and publish.
    fn publish_placing(&mut self, time: f64) {
        self.settle_placing();
        let Some(p) = self.place.placing.as_ref() else { return };
        let (Some(proposals), GoalState::Read(goal)) = (p.proposals.clone(), p.goal_state.clone()) else { return };
        if p.stage == PlaceStage::Done {
            return;
        }
        let run = p.run;
        let board = self.history.head().board.clone();
        let mut outcomes = Vec::new();
        for prop in &proposals {
            let mut ids = Vec::new();
            for (cid, why) in place::rank(&board, prop, &goal) {
                let Some(c) = prop.candidates.iter().find(|c| c.id == cid) else { continue };
                let id = format!("{ID_PREFIX}{run}-{}-{cid}", prop.reference);
                self.emit(
                    time,
                    BoardEvent::PlacementSuggested {
                        id: id.clone(),
                        reference: prop.reference.clone(),
                        x_mm: c.pose.position[0],
                        y_mm: c.pose.position[1],
                        rotation_deg: c.pose.rotation_deg,
                        layer: c.pose.layer,
                        reason: why,
                    },
                );
                ids.push(id);
            }
            outcomes.push(PartOutcome { reference: prop.reference.clone(), suggestions: ids, note: prop.note.clone() });
        }
        let n: usize = outcomes.iter().map(|o| o.suggestions.len()).sum();
        let parts = outcomes.iter().filter(|o| !o.suggestions.is_empty()).count();
        let Some(p) = self.place.placing.as_mut() else { return };
        p.stage = PlaceStage::Done;
        p.status = match n {
            0 if outcomes.is_empty() => "No parts to place.".into(),
            0 => "No better spot was found.".into(),
            n => format!(
                "{n} suggestion(s) for {parts} part(s), ranked by {}: accept or reject them under Suggestions in the Inspector.",
                goal_words(&goal)
            ),
        };
        p.outcomes = outcomes;
    }

    /// The model loaded: a waiting goal is read.
    pub(crate) fn run_pending_place(&mut self, _time: f64) {
        if self.place.placing.as_ref().is_some_and(|p| p.goal_state == GoalState::WaitingForModel) {
            self.read_goal();
        }
    }

    /// The model won't come: rank by score.
    pub(crate) fn drop_pending_place(&mut self, time: f64) {
        if let Some(p) = self.place.placing.as_mut().filter(|p| p.goal_state == GoalState::WaitingForModel) {
            p.goal_state = GoalState::Read(Goal::Score);
            p.stage = PlaceStage::Working;
            p.read_by = BY_SCORE.into();
            self.publish_placing(time);
        }
    }

    pub(crate) fn on_place_response(&mut self, r: &ModelResponse, time: f64) -> bool {
        let Some(p) = self.place.placing.as_ref() else { return false };
        let GoalState::Reading(id) = p.goal_state else { return false };
        let (goal, note) = match r {
            ModelResponse::Decision { request_id, json, .. } if *request_id == id => {
                let placing: Vec<String> = p.proposals.iter().flatten().map(|q| q.reference.clone()).collect();
                match place::read_goal(json, &self.history.head().board, &p.goal, &placing) {
                    Some(g) => (g, None),
                    None => (Goal::Score, Some("The model's reading of the goal couldn't be used: ranked by score.".to_string())),
                }
            }
            ModelResponse::Error { request_id: Some(request_id), message } if *request_id == id => {
                (Goal::Score, Some(format!("The model failed to read the goal ({message}): ranked by score.")))
            }
            _ => return false,
        };
        if let Some(p) = self.place.placing.as_mut() {
            p.goal_state = GoalState::Read(goal.clone());
            p.read_by = match note {
                Some(n) => n,
                None => format!("{}: ranked by {}.", p.read_by, goal_words(&goal)),
            };
        }
        self.publish_placing(time);
        true
    }
}

/// The Assistant tab's placement section (SPEC 14.9).
pub fn place_section(ui: &mut egui::Ui, st: &mut ViewerState) {
    use egui::RichText;
    let time = ui.input(|i| i.time);
    ui.label(RichText::new("Placement proposals").strong());
    let working = st.place.placing.as_ref().is_some_and(Placing::working);
    ui.add(
        egui::TextEdit::singleline(&mut st.place.goal)
            .hint_text("Goal (optional): keep U201 close to J202")
            .desired_width(ui.available_width().max(120.0)),
    );
    let selected = st.selected_parts().len();
    ui.horizontal(|ui| {
        let sel = ui
            .add_enabled(!working && selected > 0, egui::Button::new(format!("Suggest for selection ({selected})")))
            .on_hover_text("Better spots for the selected parts, with their companions moved along");
        if sel.clicked() {
            st.start_placing(time, false);
        }
        let worst = ui
            .add_enabled(!working, egui::Button::new("Find worst"))
            .on_hover_text("The five parts with the largest share of wire length and crossings, and better spots for each");
        if worst.clicked() {
            st.start_placing(time, true);
        }
    });
    if !st.place.goal.trim().is_empty() && st.assistant.ready_name().is_none() {
        ui.label(RichText::new("Reading a goal needs the assistant model; without it, spots are ranked by score.").small().weak());
    }
    let Some(p) = st.place.placing.as_ref() else { return };
    let (stage, status, read_by, outcomes) = (p.stage, p.status.clone(), p.read_by.clone(), p.outcomes.clone());
    let pending: std::collections::BTreeMap<String, String> =
        st.pending_suggestions().into_iter().map(|s| (s.id, s.reason)).collect();
    let shown = st.shown_suggestion().map(|s| s.id);
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            if stage == PlaceStage::Working {
                ui.spinner();
            }
            ui.label(&status);
        });
        if !read_by.is_empty() {
            ui.label(RichText::new(format!("{read_by} Spots found, checked and ranked by code.")).small().weak());
        }
        if stage == PlaceStage::WaitingForModel && st.assistant.asking {
            ui.label(format!(
                "Reading the goal needs an assistant model: {}. It downloads once and runs in this browser.",
                st.assistant.info().describe()
            ));
            ui.horizontal(|ui| {
                if ui.button("Download").clicked() {
                    st.assistant.load();
                }
                if ui.button("Rank by score").clicked() {
                    st.assistant.not_now();
                    st.drop_pending_place(time);
                }
            });
        }
        if let crate::assistant::ModelState::Loading { progress, .. } = &st.assistant.state {
            if stage == PlaceStage::WaitingForModel {
                ui.add(egui::ProgressBar::new(*progress as f32).show_percentage().text(format!("Loading {}", st.assistant.info().name)));
            }
        }
        for o in &outcomes {
            ui.horizontal_wrapped(|ui| {
                if ui.link(&o.reference).on_hover_text("Select and centre").clicked() {
                    st.find(time, &o.reference);
                }
                let open = o.suggestions.iter().filter(|id| pending.contains_key(*id)).count();
                if o.suggestions.is_empty() {
                    ui.label(RichText::new(o.note.as_deref().unwrap_or("no suggestion")).weak());
                } else {
                    ui.label(format!("{} suggestion(s), {open} pending", o.suggestions.len()));
                }
            });
            for id in o.suggestions.iter().filter(|id| pending.contains_key(*id)) {
                let on = shown.as_deref() == Some(id.as_str());
                if ui.selectable_label(on, RichText::new(format!("  • {}", pending[id])).small()).on_hover_text("Show it on the board").clicked() {
                    st.show_suggestion(id);
                }
            }
        }
        ui.horizontal(|ui| {
            if working {
                if ui.small_button("Cancel").on_hover_text("Stop, and reject this run's suggestions").clicked() {
                    st.cancel_placing(time);
                }
            } else {
                if !pending.is_empty() && ui.small_button("Reject all").clicked() {
                    st.cancel_placing(time);
                    return;
                }
                if ui.small_button("Close").on_hover_text("Close this report; the suggestions stay").clicked() {
                    st.close_placing();
                }
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Persisted, ViewerState};

    fn wait(st: &mut ViewerState) {
        for _ in 0..2000 {
            st.pump_place(1.0);
            if st.place.placing.as_ref().is_some_and(|p| !p.working()) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("the search never finished");
    }

    #[test]
    fn find_worst_publishes_checked_suggestions() {
        let mut st = ViewerState::new(Persisted::default(), None);
        st.stop_router();
        let before = st.scores().0;
        st.start_placing(1.0, true);
        wait(&mut st);
        let p = st.place.placing.as_ref().unwrap();
        assert_eq!(p.stage, PlaceStage::Done, "{}", p.status);
        let pending = st.pending_suggestions();
        assert!(!pending.is_empty(), "{}", st.place.placing.as_ref().unwrap().status);
        assert!(pending.iter().all(|s| s.id.starts_with("assist1-") && s.reason.contains("wire")));
        // Accepting one lowers the score and moves the part.
        let s = pending[0].clone();
        st.resolve_suggestion(2.0, &s.id, true);
        st.stop_router();
        let fp = &st.history.head().board.footprints[&s.reference];
        assert!((fp.position[0] - s.x_mm).abs() < 1e-9 && (fp.position[1] - s.y_mm).abs() < 1e-9);
        assert!(pcb_core::placement::propose::cost(st.scores().0) < pcb_core::placement::propose::cost(before));
        // A new run rejects the last run's pending ones.
        assert!(!st.pending_suggestions().is_empty());
        st.start_placing(3.0, true);
        assert!(st.pending_suggestions().iter().all(|s| !s.id.starts_with("assist1-")));
    }

    #[test]
    fn a_goal_without_a_model_ranks_by_score() {
        let mut st = ViewerState::new(Persisted::default(), None);
        st.stop_router();
        st.place.goal = "keep it on the top side".into();
        st.start_placing(1.0, true);
        // No model yet: the run asks, and the user picks Rank by score.
        assert_eq!(st.place.placing.as_ref().unwrap().goal_state, GoalState::WaitingForModel);
        st.drop_pending_place(1.0);
        wait(&mut st);
        let p = st.place.placing.as_ref().unwrap();
        assert_eq!(p.goal_state, GoalState::Read(Goal::Score));
        assert!(p.read_by.contains("needs the assistant model"), "{}", p.read_by);
    }

    #[test]
    fn selection_needed() {
        let mut st = ViewerState::new(Persisted::default(), None);
        st.selection = Default::default();
        st.start_placing(1.0, false);
        assert!(st.place.placing.is_none());
        assert!(st.notices.last().unwrap().error);
    }
}
