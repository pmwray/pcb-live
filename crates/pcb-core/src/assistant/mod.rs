//! The assistant model's side of SPEC 14.1: the model list, the JSON
//! messages between the viewer and the model worker's shim, and the
//! prompts. Prompts and the checks on what comes back are built here so
//! they are unit-tested natively; the worker only runs them.
//!
//! The model gets facts packets (14.3) and choices, nothing else, and its
//! decisions are always checked against the choices it was given.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::assist::{Action, MAX_ACTIONS};

pub mod ask;
pub mod draft;
pub mod place;
pub mod eval;

/// One model in the settings list (14.1).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelInfo {
    /// WebLLM's prebuilt model ID.
    pub id: &'static str,
    pub name: &'static str,
    /// The download, roughly.
    pub size_mb: u32,
    /// A 1–1.5B model: Ask the board uses intent-first mode with it (14.8).
    pub small: bool,
    pub note: &'static str,
}

/// The model list, default first, then by size. The 1.5B is the default:
/// Qwen 2.5 3B gave gibberish on a GPU with a 256 MB storage-buffer limit,
/// and the 1.5B matched the templates on the eval suite (14.10). The
/// larger ones are WebLLM's `q4f32_1` builds, which need no `shader-f16`;
/// DeepSeek R1 and Qwen 3.5 reason first, and the shim runs them with
/// thinking off.
pub const MODELS: &[ModelInfo] = &[
    ModelInfo {
        id: "Qwen2.5-1.5B-Instruct-q4f16_1-MLC",
        name: "Qwen 2.5 1.5B",
        size_mb: 1000,
        small: true,
        note: "The default: runs on most GPUs, tablets included",
    },
    ModelInfo {
        id: "Phi-3.5-mini-instruct-q4f16_1-MLC",
        name: "Phi 3.5 mini (3.8B)",
        size_mb: 2200,
        small: false,
        note: "A 3–4B model for desktop GPUs",
    },
    ModelInfo {
        id: "gemma-4-E2B-it-q4f32_1-MLC",
        name: "Gemma 4 E2B",
        size_mb: 2800,
        small: false,
        note: "A desktop GPU with about 4 GB free",
    },
    ModelInfo {
        id: "DeepSeek-R1-Distill-Llama-8B-q4f32_1-MLC",
        name: "DeepSeek R1 Distill (Llama 8B)",
        size_mb: 4500,
        small: false,
        note: "A reasoning model, run with thinking off; a desktop GPU with about 6 GB free",
    },
    ModelInfo {
        id: "Qwen3.5-9B-q4f32_1-MLC",
        name: "Qwen 3.5 9B",
        size_mb: 5100,
        small: false,
        note: "The largest, run with thinking off; a desktop GPU with about 8 GB free",
    },
];

pub fn default_model() -> &'static ModelInfo {
    &MODELS[0]
}

pub fn model(id: &str) -> Option<&'static ModelInfo> {
    MODELS.iter().find(|m| m.id == id)
}

impl ModelInfo {
    /// "Phi 3.5 mini (3.8B), about 2.2 GB".
    pub fn describe(&self) -> String {
        format!("{}, about {:.1} GB", self.name, f64::from(self.size_mb) / 1000.0)
    }
}

pub type RequestId = u64;

/// One chat message, as WebLLM takes them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

impl ChatMessage {
    pub fn system(c: impl Into<String>) -> Self {
        Self { role: "system".into(), content: c.into() }
    }
    pub fn user(c: impl Into<String>) -> Self {
        Self { role: "user".into(), content: c.into() }
    }
}

/// What a decision step may pick (14.0).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Choice {
    pub id: String,
    pub label: String,
    /// What it does ([`crate::assist::ActionCommand::effect`]), shown to the model.
    #[serde(default)]
    pub effect: String,
}

impl From<&Action> for Choice {
    fn from(a: &Action) -> Self {
        Self { id: a.id.clone(), label: a.label.clone(), effect: a.command.effect().to_string() }
    }
}

/// Viewer → model worker (14.1). The viewer builds the messages and the
/// schema from the packet and choices, so the worker holds no prompts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum ModelRequest {
    /// Download if needed, then load into the GPU.
    Load { model_id: String },
    /// A constrained choice: the reply must match `schema`.
    Decide { request_id: RequestId, messages: Vec<ChatMessage>, schema: Value, max: usize },
    /// Free text, streamed back as `Token`s.
    Write { request_id: RequestId, messages: Vec<ChatMessage> },
    Embed { request_id: RequestId, texts: Vec<String> },
    Cancel { request_id: RequestId },
}

/// Model worker → viewer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum ModelResponse {
    /// No WebGPU, or the page cannot start the worker; templates only.
    Unavailable { reason: String },
    /// `progress` runs 0–1.
    LoadProgress { progress: f64, text: String },
    Loaded { model_id: String, load_ms: f64 },
    /// The raw JSON the model returned, checked by [`read_decision`].
    Decision { request_id: RequestId, json: String, probabilities: Option<Vec<f64>> },
    Token { request_id: RequestId, text: String },
    Done { request_id: RequestId },
    Embedded { request_id: RequestId, vectors: Vec<Vec<f32>> },
    Error { request_id: Option<RequestId>, message: String },
}

/// The JSON schema a `Decide` reply must meet: `{"ids": [...]}`, each an
/// ID from `choices`, at most `max`.
pub fn decide_schema(choices: &[Choice], max: usize) -> Value {
    let ids: Vec<&str> = choices.iter().map(|c| c.id.as_str()).collect();
    json!({
        "type": "object",
        "properties": {
            "ids": { "type": "array", "items": { "type": "string", "enum": ids }, "maxItems": max }
        },
        "required": ["ids"]
    })
}

const SYSTEM: &str = "You help someone lay out a printed circuit board in pcb-live. \
You are given a facts packet that code computed from the board; it is all you know. \
Use only part references, pins and net names that appear in it, and never invent \
coordinates or values. Be brief and concrete.";

/// The facts packet as compact JSON, its `actions` left out: the choices
/// carry them.
fn packet_text(packet: &Value) -> String {
    let mut p = packet.clone();
    if let Some(o) = p.as_object_mut() {
        o.remove("actions");
    }
    p.to_string()
}

/// The decision step: which of `choices` help most (14.4).
pub fn decide_messages(what: &str, packet: &Value, choices: &[Choice], max: usize) -> Vec<ChatMessage> {
    // The template's own picks are left out: shown them, a model copies
    // them, and the eval suite can't tell whether it chooses (14.10).
    let list: Vec<String> = choices
        .iter()
        .map(|c| if c.effect.is_empty() { format!("- {}: {}", c.id, c.label) } else { format!("- {}: {} ({})", c.id, c.label, c.effect) })
        .collect();
    let user = format!(
        "{what}

Facts:
{}

Action buttons:
{}

Pick up to {max} buttons that would help most, best first, as {{\"ids\": [...]}}. Lead with the button that deals with the main problem.",
        packet_text(packet),
        list.join("
"),
    );
    vec![ChatMessage::system(SYSTEM), ChatMessage::user(user)]
}

/// Where [`write_template`] takes the chosen buttons' text.
pub const BUTTONS_SLOT: &str = "{{buttons}}";

/// The sentence on the chosen buttons, from their labels. The eval page
/// (`assist-evals/eval.js`) has a copy of this; keep them the same.
pub fn buttons_text(labels: &[String]) -> String {
    if labels.is_empty() {
        "There are no buttons to describe.".to_string()
    } else {
        let list: Vec<String> = labels.iter().map(|l| format!("- {l}")).collect();
        format!("Then one sentence for each of these buttons, saying why it helps:
{}", list.join("
"))
    }
}

/// The write prompt with [`BUTTONS_SLOT`] where the chosen buttons go.
pub fn write_template(what: &str, packet: &Value, template: &str) -> Vec<ChatMessage> {
    let user = format!(
        "{what}

Facts:
{}

Explain in two or three sentences what is wrong and why. {BUTTONS_SLOT}
Plain text, no lists or headings. An answer written by a fixed rule, for comparison:
{template}",
        packet_text(packet)
    );
    vec![ChatMessage::system(SYSTEM), ChatMessage::user(user)]
}

/// The written answer: what is wrong and why, then one sentence for each
/// chosen button (14.4). `template` is the fixed-text answer, given as an
/// example (14.3).
pub fn write_messages(what: &str, packet: &Value, chosen: &[Choice], template: &str) -> Vec<ChatMessage> {
    let labels: Vec<String> = chosen.iter().map(|c| c.label.clone()).collect();
    let text = buttons_text(&labels);
    write_template(what, packet, template)
        .into_iter()
        .map(|m| ChatMessage { content: m.content.replacen(BUTTONS_SLOT, &text, 1), ..m })
        .collect()
}

/// The IDs from a `Decide` reply that are in `choices`, without repeats,
/// at most `max` (and never more than [`MAX_ACTIONS`]). `None` if the
/// reply is not the expected JSON.
pub fn read_decision(json: &str, choices: &[Choice], max: usize) -> Option<Vec<String>> {
    let v: Value = serde_json::from_str(json.trim()).ok()?;
    let ids = v.get("ids")?.as_array()?;
    let mut out: Vec<String> = Vec::new();
    for id in ids.iter().filter_map(Value::as_str) {
        if choices.iter().any(|c| c.id == id) && !out.iter().any(|o| o == id) {
            out.push(id.to_string());
        }
    }
    out.truncate(max.min(MAX_ACTIONS));
    Some(out)
}

/// A fixed request for **Test on this device** (14.1).
pub fn device_test_messages() -> Vec<ChatMessage> {
    vec![
        ChatMessage::system(SYSTEM),
        ChatMessage::user(
            "Facts: {\"kind\":\"Clearance\",\"gap_mm\":0.08,\"required_mm\":0.2,\"a\":\"track on +3V3\",\"b\":\"pad U1.4 on GND\"}\n\
Explain in two sentences what is wrong.",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choices() -> Vec<Choice> {
        ["select:U1", "move:C3", "route:+3V3", "highlight:GND"]
            .iter()
            .map(|id| Choice { id: id.to_string(), label: id.to_string(), effect: String::new() })
            .collect()
    }

    #[test]
    fn the_default_model_is_first_and_lookup_works() {
        assert_eq!(default_model().id, MODELS[0].id);
        assert!(default_model().small);
        assert!(MODELS.iter().any(|m| !m.small));
        assert_eq!(model(MODELS[2].id), Some(&MODELS[2]));
        assert_eq!(model("nope"), None);
        assert!(default_model().describe().contains("GB"));
    }

    #[test]
    fn the_schema_only_allows_the_choices() {
        let s = decide_schema(&choices(), 3);
        let ids = &s["properties"]["ids"];
        assert_eq!(ids["maxItems"], 3);
        assert_eq!(ids["items"]["enum"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn decisions_are_checked_against_the_choices() {
        let c = choices();
        assert_eq!(read_decision(r#"{"ids":["move:C3","select:U1"]}"#, &c, 3), Some(vec!["move:C3".into(), "select:U1".into()]));
        // Made-up and repeated IDs are dropped; the count is capped.
        assert_eq!(
            read_decision(r#"{"ids":["delete:all","move:C3","move:C3","select:U1","route:+3V3","highlight:GND"]}"#, &c, 5),
            Some(vec!["move:C3".into(), "select:U1".into(), "route:+3V3".into()])
        );
        assert_eq!(read_decision("not json", &c, 3), None);
        assert_eq!(read_decision(r#"{"other":1}"#, &c, 3), None);
    }

    #[test]
    fn prompts_carry_the_facts_but_not_the_action_commands() {
        let packet = json!({"reference": "U1", "actions": [{"id": "move:C3", "command": {"secret": 1}}]});
        let m = decide_messages("Review part U1.", &packet, &choices(), 3);
        assert_eq!(m[0].role, "system");
        assert!(m[1].content.contains("\"reference\":\"U1\""));
        assert!(!m[1].content.contains("secret"));
        assert!(m[1].content.contains("- move:C3"));
        let w = write_messages("Review part U1.", &packet, &choices()[..1], "U1 is fine.");
        assert!(w[1].content.contains("U1 is fine."));
        assert!(w[1].content.contains("- select:U1"));
    }

    #[test]
    fn messages_round_trip_with_tag_and_payload() {
        let r = ModelRequest::Decide { request_id: 4, messages: device_test_messages(), schema: decide_schema(&choices(), 2), max: 2 };
        let s = serde_json::to_string(&r).unwrap();
        assert!(s.starts_with("{\"type\":\"Decide\",\"payload\":"));
        assert_eq!(serde_json::from_str::<ModelRequest>(&s).unwrap(), r);
        let t: ModelResponse = serde_json::from_str(r#"{"type":"Token","payload":{"request_id":4,"text":"Hi"}}"#).unwrap();
        assert_eq!(t, ModelResponse::Token { request_id: 4, text: "Hi".into() });
    }
}
