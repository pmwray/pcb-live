//! The assistant model in the viewer (SPEC 14.1): the link to the model
//! worker, the model's state, the download prompt and the device test.
//!
//! The web build talks to `assistant.js` (loaded by the page), which runs
//! WebLLM in its own Web Worker. The desktop build has no model: Explain
//! answers there come from templates, as they do on the web before the
//! model is loaded or without WebGPU.

use std::collections::VecDeque;

use pcb_core::assistant::{self, ModelRequest, ModelResponse, RequestId};

use crate::assist::ExplainTarget;

/// Where requests go and responses come from.
pub trait ModelLink {
    fn send(&mut self, r: ModelRequest);
    /// Responses that have arrived since the last call.
    fn poll(&mut self) -> Vec<ModelResponse>;
}

/// No model here: answers every Load with `Unavailable`.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub struct NoModel {
    reason: &'static str,
    out: VecDeque<ModelResponse>,
}

#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
impl NoModel {
    pub fn new(reason: &'static str) -> Self {
        Self { reason, out: VecDeque::new() }
    }
}

impl ModelLink for NoModel {
    fn send(&mut self, r: ModelRequest) {
        if matches!(r, ModelRequest::Load { .. }) {
            self.out.push_back(ModelResponse::Unavailable { reason: self.reason.into() });
        }
    }
    fn poll(&mut self) -> Vec<ModelResponse> {
        self.out.drain(..).collect()
    }
}

/// The link this build uses.
pub fn link(ctx: Option<egui::Context>) -> Box<dyn ModelLink> {
    #[cfg(target_arch = "wasm32")]
    return Box::new(web::WebModel::new(ctx));
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = ctx;
        Box::new(NoModel::new("the desktop viewer answers from templates; the model runs in the web viewer"))
    }
}

/// The eval suite's scores, shipped with the viewer (SPEC 14.1, 14.10).
pub fn eval_report() -> Option<&'static pcb_core::assistant::eval::EvalReport> {
    static REPORT: std::sync::OnceLock<Option<pcb_core::assistant::eval::EvalReport>> = std::sync::OnceLock::new();
    REPORT.get_or_init(|| serde_json::from_str(include_str!("../assist-evals/assistant-evals.json")).ok()).as_ref()
}

/// One line of scores: the share of expected names mentioned, per feature.
pub fn score_line(s: &pcb_core::assistant::eval::ModelScores) -> String {
    let parts: Vec<String> = ["drc", "airwire", "part"]
        .iter()
        .filter_map(|k| s.features.get(*k).map(|f| format!("{k} {:.0}%", f.names * 100.0)))
        .collect();
    parts.join(" · ")
}

#[derive(Clone, Debug, PartialEq)]
pub enum ModelState {
    /// Nothing asked yet: whether WebGPU works is found out on first Load.
    NotLoaded,
    Unavailable(String),
    Loading { model_id: String, progress: f64, text: String },
    Ready { model_id: String, load_ms: f64 },
    Failed(String),
}

/// The device test's result (14.1).
#[derive(Clone, Debug, PartialEq)]
pub struct DeviceTest {
    pub model_id: String,
    pub load_ms: Option<f64>,
    /// While `Some`, the test request is running: its id and start time.
    pub running: Option<(RequestId, f64)>,
    pub tokens: usize,
    pub chars: usize,
    pub answer_s: Option<f64>,
}

impl DeviceTest {
    pub fn describe(&self) -> String {
        let load = match self.load_ms {
            Some(ms) => format!("loaded in {:.1} s", ms / 1000.0),
            None if self.running.is_none() && self.answer_s.is_none() => return "loading the model…".to_string(),
            None => "already loaded".to_string(),
        };
        match (self.answer_s, &self.running) {
            (Some(s), _) => format!(
                "{load}; answered {} tokens in {s:.1} s ({:.1} tokens/s)",
                self.tokens,
                self.tokens as f64 / s.max(0.001)
            ),
            (None, Some(_)) => format!("{load}; answering… {} tokens", self.tokens),
            (None, None) => format!("{load}; waiting"),
        }
    }
}

pub struct Assistant {
    link: Box<dyn ModelLink>,
    pub state: ModelState,
    /// The chosen model (persisted).
    pub model_id: String,
    /// "Not now" was pressed: answers stay templates until a Download.
    pub declined: bool,
    /// The Explain waiting for the download prompt or the load.
    pub pending: Option<ExplainTarget>,
    /// The download prompt is up.
    pub asking: bool,
    pub test: Option<DeviceTest>,
    next_id: RequestId,
}

impl Assistant {
    pub fn new(link: Box<dyn ModelLink>, model_id: Option<String>) -> Self {
        let model_id = model_id.filter(|id| assistant::model(id).is_some()).unwrap_or_else(|| assistant::default_model().id.to_string());
        Self { link, state: ModelState::NotLoaded, model_id, declined: false, pending: None, asking: false, test: None, next_id: 1 }
    }

    pub fn info(&self) -> &'static assistant::ModelInfo {
        assistant::model(&self.model_id).unwrap_or(assistant::default_model())
    }

    pub fn ready(&self) -> bool {
        matches!(&self.state, ModelState::Ready { model_id, .. } if *model_id == self.model_id)
    }

    pub fn loading(&self) -> bool {
        matches!(self.state, ModelState::Loading { .. })
    }

    /// The name of the loaded model, for "by …".
    pub fn ready_name(&self) -> Option<&'static str> {
        self.ready().then(|| self.info().name)
    }

    pub fn id(&mut self) -> RequestId {
        self.next_id += 1;
        self.next_id
    }

    pub fn send(&mut self, r: ModelRequest) {
        self.link.send(r);
    }

    pub fn poll(&mut self) -> Vec<ModelResponse> {
        self.link.poll()
    }

    /// Start the download and load of the chosen model.
    pub fn load(&mut self) {
        self.declined = false;
        self.asking = false;
        if self.ready() || self.loading() {
            return;
        }
        self.state = ModelState::Loading { model_id: self.model_id.clone(), progress: 0.0, text: "Starting…".into() };
        let model_id = self.model_id.clone();
        self.link.send(ModelRequest::Load { model_id });
    }

    pub fn not_now(&mut self) {
        self.declined = true;
        self.asking = false;
        self.pending = None;
    }

    /// Whether Explain should offer the download first: the chosen model
    /// isn't loaded (none is, or another one is) and can be.
    pub fn should_ask(&self) -> bool {
        !self.declined && self.can_load()
    }

    /// The chosen model isn't loaded or loading, and nothing stops it loading.
    pub fn can_load(&self) -> bool {
        !self.ready() && !self.loading() && !matches!(self.state, ModelState::Unavailable(_) | ModelState::Failed(_))
    }

    /// Pick another model; a loaded one stays until the next load.
    pub fn choose(&mut self, id: &str) {
        if assistant::model(id).is_some() && id != self.model_id {
            self.model_id = id.to_string();
            if matches!(self.state, ModelState::Failed(_)) {
                self.state = ModelState::NotLoaded;
            }
        }
    }

    /// Take a load response; `true` when the model just became ready.
    pub fn on_load_response(&mut self, r: &ModelResponse) -> bool {
        match r {
            ModelResponse::Unavailable { reason } => {
                self.state = ModelState::Unavailable(reason.clone());
                self.test = None;
            }
            ModelResponse::LoadProgress { progress, text } => {
                if let ModelState::Loading { progress: p, text: t, .. } = &mut self.state {
                    *p = progress.clamp(0.0, 1.0);
                    t.clone_from(text);
                }
            }
            ModelResponse::Loaded { model_id, load_ms } => {
                self.state = ModelState::Ready { model_id: model_id.clone(), load_ms: *load_ms };
                if let Some(t) = self.test.as_mut().filter(|t| t.model_id == *model_id) {
                    t.load_ms = Some(*load_ms);
                }
                return true;
            }
            ModelResponse::Error { request_id: None, message } if self.loading() => {
                self.state = ModelState::Failed(message.clone());
                self.test = None;
            }
            _ => {}
        }
        false
    }

    /// **Test on this device**: load the chosen model if needed, then time
    /// a fixed answer.
    pub fn start_test(&mut self, time: f64) {
        self.test = Some(DeviceTest { model_id: self.model_id.clone(), load_ms: None, running: None, tokens: 0, chars: 0, answer_s: None });
        if self.ready() {
            self.run_test(time);
        } else {
            self.load();
        }
    }

    /// The model is loaded: send the test request.
    pub fn run_test(&mut self, time: f64) {
        let id = self.id();
        let Some(t) = self.test.as_mut() else { return };
        if t.running.is_some() || t.answer_s.is_some() {
            return;
        }
        t.running = Some((id, time));
        self.link.send(ModelRequest::Write { request_id: id, messages: assistant::device_test_messages() });
    }

    /// Take a test response; `true` if it was one.
    pub fn on_test_response(&mut self, r: &ModelResponse, time: f64) -> bool {
        let Some(t) = self.test.as_mut() else { return false };
        let Some((id, started)) = t.running else { return false };
        match r {
            ModelResponse::Token { request_id, text } if *request_id == id => {
                t.tokens += 1;
                t.chars += text.chars().count();
            }
            ModelResponse::Done { request_id } if *request_id == id => {
                t.answer_s = Some(time - started);
                t.running = None;
            }
            ModelResponse::Error { request_id: Some(r), .. } if *r == id => {
                self.test = None;
            }
            _ => return false,
        }
        true
    }
}

#[cfg(target_arch = "wasm32")]
mod web {
    //! The link to `assistant.js`. Its `pcbAssistant.post` takes a JSON
    //! request; its listener gets JSON responses.

    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    use pcb_core::assistant::{ModelRequest, ModelResponse};
    use wasm_bindgen::prelude::*;

    use super::ModelLink;

    #[wasm_bindgen]
    extern "C" {
        #[wasm_bindgen(catch, js_namespace = pcbAssistant, js_name = post)]
        fn assistant_post(text: &str) -> Result<(), JsValue>;
        #[wasm_bindgen(catch, js_namespace = pcbAssistant, js_name = listen)]
        fn assistant_listen(f: &Closure<dyn FnMut(String)>) -> Result<(), JsValue>;
    }

    pub struct WebModel {
        inbox: Rc<RefCell<VecDeque<String>>>,
        /// Set when the shim is missing: every Load answers Unavailable.
        broken: Option<String>,
        out: VecDeque<ModelResponse>,
        _listener: Option<Closure<dyn FnMut(String)>>,
    }

    impl WebModel {
        pub fn new(ctx: Option<egui::Context>) -> Self {
            let inbox: Rc<RefCell<VecDeque<String>>> = Rc::default();
            let sink = inbox.clone();
            let listener = Closure::<dyn FnMut(String)>::new(move |text: String| {
                sink.borrow_mut().push_back(text);
                if let Some(c) = ctx.as_ref() {
                    c.request_repaint();
                }
            });
            match assistant_listen(&listener) {
                Ok(()) => Self { inbox, broken: None, out: VecDeque::new(), _listener: Some(listener) },
                Err(e) => Self {
                    inbox,
                    broken: Some(format!("the page has no assistant shim ({e:?})")),
                    out: VecDeque::new(),
                    _listener: None,
                },
            }
        }
    }

    impl ModelLink for WebModel {
        fn send(&mut self, r: ModelRequest) {
            if let Some(reason) = &self.broken {
                if matches!(r, ModelRequest::Load { .. }) {
                    self.out.push_back(ModelResponse::Unavailable { reason: reason.clone() });
                }
                return;
            }
            let text = match serde_json::to_string(&r) {
                Ok(t) => t,
                Err(e) => {
                    self.out.push_back(ModelResponse::Error { request_id: None, message: e.to_string() });
                    return;
                }
            };
            if let Err(e) = assistant_post(&text) {
                self.out.push_back(ModelResponse::Error { request_id: None, message: format!("{e:?}") });
            }
        }

        fn poll(&mut self) -> Vec<ModelResponse> {
            let mut v: Vec<ModelResponse> = self.out.drain(..).collect();
            for text in self.inbox.borrow_mut().drain(..) {
                match serde_json::from_str(&text) {
                    Ok(r) => v.push(r),
                    Err(e) => web_sys::console::error_1(&format!("the assistant sent a bad message: {e}").into()),
                }
            }
            v
        }
    }
}

#[cfg(test)]
pub mod fake {
    //! A scripted model for tests.

    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    #[derive(Default)]
    pub struct Script {
        pub sent: Vec<ModelRequest>,
        pub replies: VecDeque<ModelResponse>,
    }

    pub struct FakeModel(pub Rc<RefCell<Script>>);

    impl ModelLink for FakeModel {
        fn send(&mut self, r: ModelRequest) {
            self.0.borrow_mut().sent.push(r);
        }
        fn poll(&mut self) -> Vec<ModelResponse> {
            self.0.borrow_mut().replies.drain(..).collect()
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_shipped_eval_scores_parse_and_include_the_templates() {
        let r = super::eval_report().expect("assistant-evals.json parses");
        assert!(r.cases > 0);
        assert!(super::score_line(&r.templates).contains("part"));
    }
}
