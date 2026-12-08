//! Ask the board (SPEC 14.8): a question in the Assistant tab, answered
//! from read-only queries.
//!
//! The model plans (one `Decide`: which queries, with which names), code
//! runs the queries on the board as drawn, and the model words the results
//! (`Write`). Small models plan one query (intent-first); larger ones up
//! to four, and see the last two turns for follow-ups. With no model the
//! question waits for the download, or says it needs the model.

use pcb_core::assist::query::{self, QueryInput, QueryOutcome, CALLS_MAX};
use pcb_core::assistant::ask::{self, Turn};
use pcb_core::assistant::{ModelRequest, ModelResponse, RequestId};

use crate::state::ViewerState;

/// The Ask box and its answers.
#[derive(Default)]
pub struct Ask {
    pub input: String,
    /// Earlier answers, oldest first.
    pub turns: Vec<Turn>,
    pub current: Option<AskAnswer>,
    /// A question waiting for the model to load.
    pub pending: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AskStage {
    Planning(RequestId),
    Writing(RequestId),
}

#[derive(Clone, Debug, PartialEq)]
pub struct AskAnswer {
    pub question: String,
    /// The queries code ran, and what each returned.
    pub outcomes: Vec<QueryOutcome>,
    pub text: String,
    pub by: String,
    pub stage: Option<AskStage>,
}

impl AskAnswer {
    pub fn working(&self) -> bool {
        self.stage.is_some()
    }
}

/// Shown when there is no model to ask.
pub const NEEDS_MODEL: &str = "Ask the board needs the assistant model: it reads the question, picks queries, and words what code finds. \
Download it below, or use Explain on a marker, airwire or part, which answers from templates without it.";

impl ViewerState {
    /// How many queries the chosen model may plan: one for small models
    /// (intent-first), else up to four.
    fn ask_calls(&self) -> usize {
        if self.assistant.info().small {
            1
        } else {
            CALLS_MAX
        }
    }

    /// Ask `question`, replacing the showing answer.
    pub fn ask(&mut self, question: &str) {
        let question = question.trim().to_string();
        if question.is_empty() {
            return;
        }
        self.cancel_ask();
        let Some(name) = self.assistant.ready_name() else {
            let text = if self.assistant.loading() || self.assistant.should_ask() {
                // The download prompt shows; the question runs once loaded.
                self.assistant.asking = !self.assistant.loading();
                self.ask.pending = Some(question.clone());
                "Waiting for the assistant model…".to_string()
            } else {
                NEEDS_MODEL.to_string()
            };
            self.ask.current = Some(AskAnswer { question, outcomes: Vec::new(), text, by: String::new(), stage: None });
            return;
        };
        let calls = self.ask_calls();
        let id = self.assistant.id();
        self.assistant.send(ModelRequest::Decide {
            request_id: id,
            messages: ask::plan_messages(&question, &self.ask.turns, calls),
            schema: ask::plan_schema(calls),
            max: calls,
        });
        self.ask.current =
            Some(AskAnswer { question, outcomes: Vec::new(), text: String::new(), by: name.into(), stage: Some(AskStage::Planning(id)) });
    }

    fn cancel_ask(&mut self) {
        if let Some(AskStage::Planning(id) | AskStage::Writing(id)) = self.ask.current.as_mut().and_then(|a| a.stage.take()) {
            self.assistant.send(ModelRequest::Cancel { request_id: id });
        }
    }

    pub fn clear_ask(&mut self) {
        self.cancel_ask();
        self.ask.current = None;
        self.ask.turns.clear();
    }

    /// The model won't come (declined, unavailable or failed): the waiting
    /// question says it needs the model.
    pub(crate) fn drop_pending_ask(&mut self) {
        if self.ask.pending.take().is_some() {
            if let Some(a) = self.ask.current.as_mut() {
                a.text = NEEDS_MODEL.to_string();
            }
        }
    }

    /// Run the question that waited for the load.
    pub(crate) fn run_pending_ask(&mut self) {
        if let Some(q) = self.ask.pending.take() {
            self.ask(&q);
        }
    }

    /// Run the planned queries on the board as drawn.
    fn run_queries(&mut self, calls: &[query::QueryCall]) -> Vec<QueryOutcome> {
        let ctx = self.assist_context();
        let decoupling = self.router.decoupling();
        let cfg = self.router.route_config();
        let ratsnest = self.history.ratsnest().clone();
        let board = &self.history.state().board;
        let blockers = |net, from, to| pcb_router::blockers::airwire_blockers(board, &cfg, net, from, to);
        let input = QueryInput { board, ctx: &ctx, ratsnest: &ratsnest, drc: self.drc_markers(), decoupling: &decoupling, part_rules: self.part_rules(), blockers: Some(&blockers) };
        query::run_all(&input, calls)
    }

    /// A model response for the showing answer; `true` if it was one.
    pub(crate) fn on_ask_response(&mut self, r: &ModelResponse) -> bool {
        let Some(stage) = self.ask.current.as_ref().and_then(|a| a.stage.clone()) else { return false };
        let follow_ups = self.ask_calls() > 1;
        match (r, stage) {
            (ModelResponse::Decision { request_id, json, .. }, AskStage::Planning(id)) if *request_id == id => {
                let calls = ask::read_plan(json, self.ask_calls()).unwrap_or_default();
                let a = self.ask.current.as_mut().unwrap();
                if calls.is_empty() {
                    a.text = format!("The model's plan couldn't be read, so no query ran. Try asking another way. (It replied: {})", json.trim());
                    a.stage = None;
                    return true;
                }
                let outcomes = self.run_queries(&calls);
                let next = self.assistant.id();
                let a = self.ask.current.as_mut().unwrap();
                let messages = ask::answer_messages(&a.question, &self.ask.turns, &outcomes, follow_ups);
                a.outcomes = outcomes;
                a.stage = Some(AskStage::Writing(next));
                self.assistant.send(ModelRequest::Write { request_id: next, messages });
            }
            (ModelResponse::Token { request_id, text }, AskStage::Writing(id)) if *request_id == id => {
                self.ask.current.as_mut().unwrap().text.push_str(text);
            }
            (ModelResponse::Done { request_id }, AskStage::Writing(id)) if *request_id == id => {
                let a = self.ask.current.as_mut().unwrap();
                a.text = a.text.trim().to_string();
                if a.text.is_empty() {
                    a.text = ask::plain_answer(&a.outcomes);
                }
                a.stage = None;
                let turn = Turn { question: a.question.clone(), answer: a.text.clone() };
                self.ask.turns.push(turn);
                if self.ask.turns.len() > 8 {
                    self.ask.turns.remove(0);
                }
            }
            (ModelResponse::Error { request_id: Some(rid), message }, AskStage::Planning(id) | AskStage::Writing(id)) if *rid == id => {
                let a = self.ask.current.as_mut().unwrap();
                a.text = if a.outcomes.is_empty() {
                    format!("The model failed: {message}")
                } else {
                    format!("The model failed ({message}); what the queries found:\n{}", ask::plain_answer(&a.outcomes))
                };
                a.stage = None;
            }
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assist::tests::{last_id, reply, with_fake_model};

    fn loaded() -> (ViewerState, std::rc::Rc<std::cell::RefCell<crate::assistant::fake::Script>>) {
        let (mut st, script) = with_fake_model();
        st.assistant.load();
        let model_id = st.assistant.model_id.clone();
        reply(&script, ModelResponse::Loaded { model_id, load_ms: 10.0 });
        st.pump_assistant(0.0);
        (st, script)
    }

    #[test]
    fn a_question_plans_runs_the_query_and_streams_the_answer() {
        let (mut st, script) = loaded();
        let r = st.history.state().board.footprints.keys().next().unwrap().clone();
        st.ask(&format!("What is {r}?"));
        let plan = last_id(&script);
        let Some(ModelRequest::Decide { max, .. }) = script.borrow().sent.last().cloned() else { panic!() };
        // The default model is small: intent-first.
        assert_eq!(max, 1);
        reply(&script, ModelResponse::Decision { request_id: plan, json: format!(r#"{{"query":"part_info","names":["{r}"]}}"#), probabilities: None });
        st.pump_assistant(1.0);
        let a = st.ask.current.clone().unwrap();
        assert_eq!(a.outcomes.len(), 1);
        assert_eq!(a.outcomes[0].result.as_ref().unwrap()["part"], serde_json::json!(r));
        let write = last_id(&script);
        let Some(ModelRequest::Write { messages, .. }) = script.borrow().sent.last().cloned() else { panic!() };
        assert!(messages.last().unwrap().content.contains(&r));
        reply(&script, ModelResponse::Token { request_id: write, text: format!("{r} is a part.") });
        reply(&script, ModelResponse::Done { request_id: write });
        st.pump_assistant(2.0);
        let a = st.ask.current.clone().unwrap();
        assert_eq!(a.text, format!("{r} is a part."));
        assert!(!a.working());
        assert_eq!(st.ask.turns.len(), 1);
    }

    #[test]
    fn a_bad_name_reaches_the_model_as_an_error_with_the_closest() {
        let (mut st, script) = loaded();
        st.ask("What is on the net NOPE?");
        let plan = last_id(&script);
        reply(&script, ModelResponse::Decision { request_id: plan, json: r#"{"query":"net_info","names":["NOPE"]}"#.into(), probabilities: None });
        st.pump_assistant(1.0);
        let a = st.ask.current.clone().unwrap();
        assert!(a.outcomes[0].error.as_deref().unwrap().contains("named NOPE"));
        let Some(ModelRequest::Write { .. }) = script.borrow().sent.last() else { panic!() };
        // An unreadable plan runs nothing.
        st.ask("Anything?");
        let plan = last_id(&script);
        reply(&script, ModelResponse::Decision { request_id: plan, json: "I don't know".into(), probabilities: None });
        st.pump_assistant(2.0);
        let a = st.ask.current.clone().unwrap();
        assert!(a.outcomes.is_empty() && !a.working() && a.text.contains("couldn't be read"));
    }

    #[test]
    fn without_a_model_the_question_waits_for_the_download() {
        let (mut st, script) = with_fake_model();
        st.ask("What is left to route?");
        assert!(st.assistant.asking);
        assert_eq!(st.ask.pending.as_deref(), Some("What is left to route?"));
        st.assistant.load();
        let model_id = st.assistant.model_id.clone();
        reply(&script, ModelResponse::Loaded { model_id, load_ms: 10.0 });
        st.pump_assistant(1.0);
        assert!(st.ask.current.as_ref().unwrap().working());
        assert!(matches!(script.borrow().sent.last(), Some(ModelRequest::Decide { .. })));
        // Declined: the question says it needs the model.
        let (mut st, _) = with_fake_model();
        st.ask("What is left to route?");
        st.assistant.not_now();
        st.drop_pending_ask();
        assert_eq!(st.ask.current.as_ref().unwrap().text, NEEDS_MODEL);
        st.ask("What is left to route?");
        assert_eq!(st.ask.current.as_ref().unwrap().text, NEEDS_MODEL);
    }
}
