//! Ask the board's prompts (SPEC 14.8): the plan step, in which the model
//! picks queries and copies names from the question, and the answer step,
//! in which it words the results.
//!
//! * **Intent-first** (small models, `calls == 1`): one query, as
//!   `{"query": ..., "names": [...]}`.
//! * **Planned** (larger models): up to [`CALLS_MAX`] queries, as
//!   `{"calls": [{"query": ..., "names": [...]}, ...]}`.

use serde_json::{json, Value};

use super::ChatMessage;
use crate::assist::query::{QueryCall, QueryOutcome, CALLS_MAX, NAMES_MAX, QUERIES};

const SYSTEM: &str = "You help someone lay out a printed circuit board in pcb-live. \
You can't see the board: code answers read-only queries about it. Use only part \
references, pins and net names that appear in the question or in query results, and \
never invent coordinates or values. Be brief and concrete.";

/// One earlier question and its answer, for follow-ups (larger models).
#[derive(Debug, Clone, PartialEq)]
pub struct Turn {
    pub question: String,
    pub answer: String,
}

fn call_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "query": { "type": "string", "enum": QUERIES.map(|(n, _)| n) },
            "names": { "type": "array", "items": { "type": "string" }, "maxItems": NAMES_MAX },
        },
        "required": ["query", "names"],
    })
}

/// The plan's JSON schema: one call, or up to `calls` of them.
pub fn plan_schema(calls: usize) -> Value {
    if calls <= 1 {
        return call_schema();
    }
    json!({
        "type": "object",
        "properties": { "calls": { "type": "array", "items": call_schema(), "minItems": 1, "maxItems": calls.min(CALLS_MAX) } },
        "required": ["calls"],
    })
}

const EXAMPLES: &str = r#"Examples, from another board:
- "What is connected to U3?" -> {"query": "part_info", "names": ["U3"]}
- "Is /SPI_CLK routed?" -> {"query": "unrouted", "names": ["/SPI_CLK"]}
- "How many clearance errors are there?" -> {"query": "drc_markers", "names": ["clearance"]}
- "What's left to route?" -> {"query": "unrouted", "names": []}"#;

/// The plan step: which queries answer `question`. `history` holds earlier
/// turns, for follow-ups; intent-first mode leaves it out.
pub fn plan_messages(question: &str, history: &[Turn], calls: usize) -> Vec<ChatMessage> {
    let list: Vec<String> = QUERIES.iter().map(|(n, d)| format!("- {n}: {d}")).collect();
    let ask = if calls <= 1 {
        "Pick the one query that answers the question, as {\"query\": ..., \"names\": [...]}. \
Copy part references, net names and layer names from the question into names, exactly as written."
            .to_string()
    } else {
        format!(
            "Pick up to {} queries that together answer the question, as {{\"calls\": [{{\"query\": ..., \"names\": [...]}}, ...]}}. \
Copy part references, net names and layer names from the question (or the earlier answers) into names, exactly as written. \
Use one query when one is enough.",
            calls.min(CALLS_MAX)
        )
    };
    let mut msgs = vec![ChatMessage::system(SYSTEM)];
    if calls > 1 {
        for t in history.iter().rev().take(2).rev() {
            msgs.push(ChatMessage::user(t.question.clone()));
            msgs.push(ChatMessage { role: "assistant".into(), content: t.answer.clone() });
        }
    }
    msgs.push(ChatMessage::user(format!("Queries:\n{}\n\n{EXAMPLES}\n\nQuestion: {question}\n\n{ask}", list.join("\n"))));
    msgs
}

/// The model's plan, read as the viewer reads it: the first JSON object in
/// the reply, as one call or a `calls` list; calls past `max` are dropped.
/// Query types are kept as given, so code can say a bad one is bad.
pub fn read_plan(reply: &str, max: usize) -> Option<Vec<QueryCall>> {
    let start = reply.find('{')?;
    let end = reply.rfind('}')?;
    let v: Value = serde_json::from_str(reply.get(start..=end)?).ok()?;
    let calls: Vec<QueryCall> = match v.get("calls") {
        Some(list) => serde_json::from_value(list.clone()).ok()?,
        None => vec![serde_json::from_value(v).ok()?],
    };
    Some(calls.into_iter().take(max.clamp(1, CALLS_MAX)).collect())
}

/// The answer step: word the query results.
pub fn answer_messages(question: &str, history: &[Turn], outcomes: &[QueryOutcome], follow_ups: bool) -> Vec<ChatMessage> {
    let results = serde_json::to_string(outcomes).unwrap_or_default();
    let mut msgs = vec![ChatMessage::system(SYSTEM)];
    if follow_ups {
        for t in history.iter().rev().take(2).rev() {
            msgs.push(ChatMessage::user(t.question.clone()));
            msgs.push(ChatMessage { role: "assistant".into(), content: t.answer.clone() });
        }
    }
    msgs.push(ChatMessage::user(format!(
        "Question: {question}\n\nQuery results, from code:\n{results}\n\n\
Answer the question in two to four sentences, from these results only. Name parts and nets \
exactly as the results write them. If a query failed, say what wasn't found and give the \
closest names it lists. If the results say more items were left out, say so. Plain text, no lists or headings."
    )));
    msgs
}

/// The answer when no model is loaded, or it fails: the results, plainly.
pub fn plain_answer(outcomes: &[QueryOutcome]) -> String {
    outcomes
        .iter()
        .map(|o| {
            let what = if o.call.names.is_empty() { o.call.query.clone() } else { format!("{} {}", o.call.query, o.call.names.join(", ")) };
            match (&o.result, &o.error) {
                (_, Some(e)) => format!("{what}: {e}"),
                (Some(v), None) => format!("{what}: {v}"),
                (None, None) => what,
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_read_as_one_call_or_a_list_with_prose_around_them() {
        let one = read_plan(r#"Sure: {"query": "part_info", "names": ["U205"]} done"#, 1).unwrap();
        assert_eq!(one, vec![QueryCall { query: "part_info".into(), names: vec!["U205".into()] }]);
        let many = r#"{"calls": [{"query": "a", "names": []}, {"query": "b", "names": []}, {"query": "c"}, {"query": "d"}, {"query": "e"}]}"#;
        assert_eq!(read_plan(many, 4).unwrap().len(), 4);
        assert_eq!(read_plan(many, 2).unwrap().len(), 2);
        assert!(read_plan("no json here", 1).is_none());
        assert!(read_plan(r#"{"names": ["x"]}"#, 1).is_none());
    }

    #[test]
    fn the_schemas_list_every_query_and_cap_the_calls() {
        let one = plan_schema(1).to_string();
        for (n, _) in QUERIES {
            assert!(one.contains(n), "{n}");
        }
        assert_eq!(plan_schema(9)["properties"]["calls"]["maxItems"], json!(CALLS_MAX));
        // Intent-first leaves earlier turns out; planned mode keeps the last two.
        let h = vec![Turn { question: "q1".into(), answer: "a1".into() }; 3];
        assert_eq!(plan_messages("q", &h, 1).len(), 2);
        assert_eq!(plan_messages("q", &h, 4).len(), 6);
    }
}
