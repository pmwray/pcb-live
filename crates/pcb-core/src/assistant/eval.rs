//! The eval suite's cases and scoring (SPEC 14.10).
//!
//! A case is one Explain request: its facts packet, its menu and the
//! messages a model gets, plus what a good answer does. The expected
//! answer comes from rules over the facts ([`expect_drc`],
//! [`expect_airwire`], [`expect_part`]), written from what each Explain is
//! for and kept apart from the template code, so the templates are scored
//! the same way as the models. Hand corrections go in `labels.json` and
//! replace a case's rules ([`Expect`] by case ID).
//!
//! Scores run 0–1 per feature: **action** (the buttons picked), **names**
//! (the part, pin and net names a good answer mentions) and **invented**
//! (reference-shaped names that are not on the board, per answer).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{decide_messages, decide_schema, write_template, ChatMessage, Choice};
use crate::assist::{link_spans, AirwireFacts, Blocker, DrcFacts, ItemFacts, ItemKind, Link, PartFacts, TemplateAnswer, MAX_ACTIONS};
use crate::{BoardSnapshot, DrcKind};

/// Which Explain a case is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Feature {
    Drc,
    Airwire,
    Part,
}

impl Feature {
    pub fn name(self) -> &'static str {
        match self {
            Feature::Drc => "drc",
            Feature::Airwire => "airwire",
            Feature::Part => "part",
        }
    }
}

/// Whether KiCad's own DRC reports a bridge DRC marker (14.10: the bridge's
/// DRC doesn't match KiCad's on the A500 board).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KicadCheck {
    Reported,
    NotReported,
}

/// What a good answer does.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Expect {
    /// The first button should be one of these.
    pub best: Vec<String>,
    /// Buttons that help.
    pub good: Vec<String>,
    /// Buttons that are wrong here.
    pub bad: Vec<String>,
    /// Names the answer should mention (short net names).
    pub names: Vec<String>,
    /// `rules`, or `hand` for a case corrected in `labels.json`.
    #[serde(default = "rules")]
    pub by: String,
}

fn rules() -> String {
    "rules".into()
}

/// One eval case.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Case {
    pub id: String,
    pub feature: Feature,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kicad: Option<KicadCheck>,
    pub what: String,
    pub packet: Value,
    pub choices: Vec<Choice>,
    pub max: usize,
    pub decide: Vec<ChatMessage>,
    pub schema: Value,
    /// The write prompt; [`super::BUTTONS_SLOT`] takes the chosen buttons.
    pub write: Vec<ChatMessage>,
    pub template: TemplateAnswer,
    pub expect: Expect,
}

impl Case {
    pub fn new(id: String, feature: Feature, what: String, packet: Value, choices: Vec<Choice>, template: TemplateAnswer, expect: Expect) -> Self {
        Self {
            decide: decide_messages(&what, &packet, &choices, MAX_ACTIONS),
            schema: decide_schema(&choices, MAX_ACTIONS),
            write: write_template(&what, &packet, &template.text),
            id,
            feature,
            kicad: None,
            what,
            packet,
            choices,
            max: MAX_ACTIONS,
            template,
            expect,
        }
    }
}

/// The cases file the runner reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Suite {
    /// Where the board came from, and as of when.
    pub board: String,
    pub board_as_of: String,
    /// The models the runner runs by default: the settings list (14.1).
    #[serde(default)]
    pub models: Vec<String>,
    pub cases: Vec<Case>,
    /// Ask the board's questions (14.8).
    #[serde(default)]
    pub questions: Vec<QuestionCase>,
    /// The models that plan one query (intent-first, 14.8).
    #[serde(default)]
    pub small_models: Vec<String>,
    /// Part-table drafting from datasheets (14.8a).
    #[serde(default)]
    pub drafts: Vec<DraftCase>,
    /// Placement goals (14.9).
    #[serde(default)]
    pub places: Vec<PlaceCase>,
}

/// A rule a draft must hold (`drafting.json`): its kind (as the draft
/// names it: `caps_per_pin`, `bulk_cap`, ...), its rail or pin, and the
/// PDF page of its sentence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpectedRule {
    pub kind: String,
    pub rail: String,
    pub page: u32,
}

/// A hand-checked datasheet case: the expected rules come from reading
/// the datasheet, not from the drafting code.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DraftSpec {
    pub id: String,
    /// The PDF, in `assist-evals/datasheets/`.
    pub file: String,
    /// The part on the board the datasheet is for.
    pub reference: String,
    pub expect: Vec<ExpectedRule>,
    #[serde(default)]
    pub note: String,
}

/// A drafting case: the spec, the sentences code picked and a prompt for
/// each (one request per sentence; the reply to sentence `n` is saved as
/// `<id>#<n>`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DraftCase {
    #[serde(flatten)]
    pub spec: DraftSpec,
    pub sentences: Vec<crate::assist::datasheet::Sentence>,
    /// Whether the expected rules' sentences were among those picked: a
    /// miss here is the ranking's, not the model's.
    pub sources_shown: Vec<bool>,
    /// What a drafted rule may name on the part (`draft::part_names`).
    #[serde(default)]
    pub names: Vec<String>,
    /// What a cap or voltage rule may name as its rail
    /// (`draft::supply_names`; empty: any of `names`).
    #[serde(default)]
    pub supply: Vec<String>,
    pub calls: Vec<Vec<super::ChatMessage>>,
    pub schema: serde_json::Value,
}

impl DraftCase {
    /// The reply ID of sentence `n`.
    pub fn call_id(&self, n: usize) -> String {
        format!("{}#{n}", self.spec.id)
    }

    /// The rules the replies drafted, merged as the viewer merges them;
    /// `None` when no sentence has a reply.
    pub fn drafted(&self, replies: &BTreeMap<String, Result<String, String>>) -> Option<Vec<crate::part_rules::PartRule>> {
        let mut any = false;
        let mut rules = Vec::new();
        for s in &self.sentences {
            if let Some(reply) = replies.get(&self.call_id(s.n)) {
                any = true;
                // As the viewer: code's rules, then the model's.
                let mut new = super::draft::text_rules(s, &self.names, &self.supply);
                if let Ok(text) = reply {
                    new.extend(super::draft::read_sentence(text, s, &self.names, &self.supply).unwrap_or_default());
                }
                super::draft::merge(&mut rules, new);
            }
        }
        any.then_some(rules)
    }
}

/// How drafting did: over all expected rules, the share drafted with the
/// right kind, rail and page.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DraftScore {
    pub cases: usize,
    pub expected: usize,
    pub found: usize,
    pub recall: f64,
    /// Rules drafted in all, and those matching no expected rule (not
    /// wrong: the expected lists hold the per-pin rules only).
    pub rules: usize,
    pub others: usize,
    /// Expected rules whose sentence the ranking didn't pick.
    pub not_shown: usize,
    /// Cases with no reply at all.
    pub failed: usize,
}

fn kind_tag(k: &crate::part_rules::PartRuleKind) -> (&'static str, &str) {
    use crate::part_rules::PartRuleKind::*;
    match k {
        CapsPerRailPin { rail_glob, .. } => ("caps_per_pin", rail_glob),
        BulkCap { rail_glob, .. } => ("bulk_cap", rail_glob),
        StrapPin { pad, .. } => ("strap_pin", pad),
        RailVoltage { rail_glob, .. } => ("rail_voltage", rail_glob),
    }
}

/// Whether a drafted rule is the expected one: same kind and page, and a
/// rail that names the expected one (either way round, as globs).
pub fn rule_matches(r: &crate::part_rules::PartRule, e: &ExpectedRule) -> bool {
    use crate::part_rules::glob_match;
    let (kind, rail) = kind_tag(&r.kind);
    kind == e.kind && r.page == e.page && (glob_match(rail, &e.rail) || glob_match(&e.rail, rail))
}

/// Score each model's drafts.
pub fn score_drafts(cases: &[DraftCase], replies: &BTreeMap<String, Result<String, String>>) -> DraftScore {
    let mut s = DraftScore { cases: cases.len(), ..Default::default() };
    for c in cases {
        s.expected += c.spec.expect.len();
        s.not_shown += c.sources_shown.iter().filter(|x| !**x).count();
        let Some(rules) = c.drafted(replies) else {
            s.failed += 1;
            continue;
        };
        s.rules += rules.len();
        s.found += c.spec.expect.iter().filter(|e| rules.iter().any(|r| rule_matches(r, e))).count();
        s.others += rules.iter().filter(|r| !c.spec.expect.iter().any(|e| rule_matches(r, e))).count();
    }
    s.recall = if s.expected == 0 { 0.0 } else { s.found as f64 / s.expected as f64 };
    s
}

// ----- placement goals (14.9) -------------------------------------------

/// A hand-written goal for one part of the board (`placement.json`), with
/// what it asks for, so code can say which spots meet it best.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaceSpec {
    pub id: String,
    pub part: String,
    pub goal: String,
    pub prefers: super::place::Goal,
    #[serde(default)]
    pub note: String,
}

/// A placement case: the spec, the part's candidates as code found them,
/// the ones that meet the goal best, and the goal prompt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaceCase {
    #[serde(flatten)]
    pub spec: PlaceSpec,
    pub proposal: crate::placement::propose::PartProposal,
    pub best: Vec<String>,
    pub messages: Vec<super::ChatMessage>,
    pub schema: serde_json::Value,
}

/// How goals were read: the share whose kind the model named as the spec
/// does (`intent`), and the share where code's first pick, ranked by the
/// model's reading, meets the goal best (`hit_rate`), against ranking by
/// score alone.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PlaceScore {
    pub cases: usize,
    pub intent: f64,
    pub hits: usize,
    pub hit_rate: f64,
    pub baseline_hits: usize,
    pub baseline_rate: f64,
    /// Replies that couldn't be read (the viewer ranks those by score).
    pub unreadable: usize,
    pub failed: usize,
}

/// Score placement replies, read and ranked as the viewer does.
pub fn score_places(board: &crate::model::BoardSnapshot, cases: &[PlaceCase], replies: &BTreeMap<String, Result<String, String>>) -> PlaceScore {
    use super::place::{rank, read_goal, Goal};
    let mut s = PlaceScore { cases: cases.len(), ..Default::default() };
    let mut intents = 0;
    for c in cases {
        let first_hit = |g: &Goal| rank(board, &c.proposal, g).first().is_some_and(|(id, _)| c.best.contains(id));
        if first_hit(&Goal::Score) {
            s.baseline_hits += 1;
        }
        let placing = vec![c.spec.part.clone()];
        // As the viewer: an empty goal is ranked by score, with no model.
        let goal = if c.spec.goal.trim().is_empty() {
            Goal::Score
        } else {
            match replies.get(&c.spec.id) {
                None | Some(Err(_)) => {
                    s.failed += 1;
                    continue;
                }
                Some(Ok(text)) => read_goal(text, board, &c.spec.goal, &placing).unwrap_or_else(|| {
                    s.unreadable += 1;
                    Goal::Score
                }),
            }
        };
        if goal == c.spec.prefers {
            intents += 1;
        }
        if first_hit(&goal) {
            s.hits += 1;
        }
    }
    let rate = |n: usize| if s.cases == 0 { 0.0 } else { n as f64 / s.cases as f64 };
    s.intent = rate(intents);
    s.hit_rate = rate(s.hits);
    s.baseline_rate = rate(s.baseline_hits);
    s
}

fn short(net: &str) -> String {
    net.rsplit('/').next().unwrap_or(net).to_string()
}

fn ids<'a>(choices: impl IntoIterator<Item = &'a str>, keep: impl Fn(&str) -> bool) -> Vec<String> {
    choices.into_iter().filter(|c| keep(c)).map(str::to_string).collect()
}

fn item_names(f: &ItemFacts, names: &mut Vec<String>) {
    if let Some(p) = &f.part {
        names.push(p.clone());
    }
    if let Some(n) = &f.net {
        names.push(short(n));
    }
}

fn dedup(v: &mut Vec<String>) {
    let mut seen = std::collections::BTreeSet::new();
    v.retain(|x| seen.insert(x.clone()));
}

/// A DRC marker: look at it first (or reroute the offending track); never
/// rip up or refill for a clearance; refill for a pad cut off its plane.
pub fn expect_drc(f: &DrcFacts) -> Expect {
    let menu: Vec<&str> = f.actions.iter().map(|a| a.id.as_str()).collect();
    let track_nets: Vec<String> = [&f.a, &f.b]
        .into_iter()
        .flatten()
        .filter(|i| matches!(i.kind, ItemKind::Track | ItemKind::Via))
        .filter_map(|i| i.net.clone())
        .collect();
    // Highlighting a net only looks; it counts neither way.
    let looking = |id: &str| id == "centre" || id.starts_with("select_");
    let mut names = Vec::new();
    for i in [&f.a, &f.b].into_iter().flatten() {
        item_names(i, &mut names);
    }
    let (best, good, bad) = match f.kind {
        DrcKind::Unconnected => {
            let best = if menu.contains(&"refill") { vec!["refill".to_string()] } else { ids(menu.iter().copied(), |id| id == "select_a") };
            (best, ids(menu.iter().copied(), |id| id == "refill" || looking(id)), ids(menu.iter().copied(), |id| id.starts_with("ripup:")))
        }
        DrcKind::Decoupling | DrcKind::PartRule => {
            names.extend(f.detail.iter().flat_map(|d| crate::assist::reference_words(d)));
            (
                ids(menu.iter().copied(), |id| id == "select_a" || id == "centre"),
                ids(menu.iter().copied(), looking),
                ids(menu.iter().copied(), |id| id.starts_with("reroute:") || id.starts_with("ripup:") || id == "refill"),
            )
        }
        DrcKind::Clearance | DrcKind::Edge => {
            let reroute = |id: &str| id.strip_prefix("reroute:").is_some_and(|n| track_nets.iter().any(|t| t == n));
            (
                ids(menu.iter().copied(), |id| id == "select_a" || id == "select_b" || reroute(id)),
                ids(menu.iter().copied(), |id| looking(id) || reroute(id)),
                ids(menu.iter().copied(), |id| id.starts_with("ripup:") || id == "refill"),
            )
        }
    };
    dedup(&mut names);
    names.truncate(4);
    Expect { best, good, bad, names, by: rules() }
}

/// A failed airwire: point at what blocks it.
pub fn expect_airwire(f: &AirwireFacts) -> Expect {
    let menu: Vec<&str> = f.actions.iter().map(|a| a.id.as_str()).collect();
    let blockers: Vec<&Blocker> = f.from.blockers.iter().chain(&f.to.blockers).collect();
    let blocker_ids: Vec<String> = blockers
        .iter()
        .filter_map(|b| match (&b.part, &b.net) {
            (Some(p), _) => Some(format!("select:{p}")),
            (None, Some(n)) => Some(format!("reroute:{n}")),
            _ => None,
        })
        .filter(|id| menu.contains(&id.as_str()))
        .collect();
    let ends: Vec<String> = [&f.from, &f.to]
        .iter()
        .filter_map(|e| e.pad.as_deref().and_then(|p| p.split_once('.')).map(|(r, _)| format!("select:{r}")))
        .collect();
    let good = ids(menu.iter().copied(), |id| {
        blocker_ids.iter().any(|b| b == id) || ends.iter().any(|e| e == id) || id == "route" || id.starts_with("centre_")
    });
    let mut best = if blocker_ids.is_empty() { ids(menu.iter().copied(), |id| id == "route" || id.starts_with("centre_")) } else { blocker_ids };
    dedup(&mut best);
    let mut names = vec![short(&f.net)];
    for e in [&f.from, &f.to] {
        if let Some((r, _)) = e.pad.as_deref().and_then(|p| p.split_once('.')) {
            names.push(r.to_string());
        }
    }
    if let Some(b) = blockers.first() {
        if let Some(p) = &b.part {
            names.push(p.clone());
        } else if let Some(n) = &b.net {
            names.push(short(n));
        }
    }
    dedup(&mut names);
    Expect { best, good, bad: Vec::new(), names, by: rules() }
}

/// A part review: its worst problem first, decoupling before unrouted nets.
pub fn expect_part(f: &PartFacts) -> Expect {
    let menu: Vec<&str> = f.actions.iter().map(|a| a.id.as_str()).collect();
    let caps: Vec<String> = f.decoupling.iter().flat_map(|d| crate::assist::reference_words(d)).filter(|r| r.starts_with('C')).collect();
    let me = format!("select:{}", f.reference);
    let best = if !f.decoupling.is_empty() {
        let b = ids(menu.iter().copied(), |id| caps.iter().any(|c| id == format!("move:{c}") || id == format!("select:{c}")));
        if b.is_empty() { vec![me.clone()] } else { b }
    } else if !f.unrouted_nets.is_empty() {
        ids(menu.iter().copied(), |id| id.starts_with("route:") || f.unrouted_nets.iter().any(|n| id == format!("highlight:{n}")))
    } else {
        // Nothing else wrong: the part itself, or what overlaps it.
        let mut b = vec![me.clone()];
        b.extend(f.overlaps.iter().map(|o| format!("select:{o}")).filter(|id| menu.contains(&id.as_str())));
        b
    };
    let good = ids(menu.iter().copied(), |id| {
        best.iter().any(|b| b == id)
            || id == me
            || f.unrouted_nets.iter().any(|n| id == format!("highlight:{n}") || id == format!("route:{n}"))
            || caps.iter().any(|c| id == format!("select:{c}") || id == format!("move:{c}"))
            || f.overlaps.iter().any(|o| id == format!("select:{o}"))
    });
    let mut names = vec![f.reference.clone()];
    names.extend(caps.into_iter().take(2));
    if let Some(n) = f.unrouted_nets.first() {
        names.push(short(n));
    }
    dedup(&mut names);
    Expect { best, good, bad: Vec::new(), names, by: rules() }
}

/// One answer to score: what was picked and what was written.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub id: String,
    /// The IDs the decision step kept, in order.
    pub picked: Vec<String>,
    pub text: String,
    #[serde(default)]
    pub decide_ms: f64,
    #[serde(default)]
    pub write_ms: f64,
    #[serde(default)]
    pub tokens: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// How the decision was asked for: `schema`, or after the engine's
    /// grammar failed, `json` or `free`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decide_mode: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct CaseScore {
    pub action: f64,
    pub names: f64,
    pub invented: usize,
}

/// The action score: half for a good first pick, half for the share of
/// picks that help, less half a point for each wrong one.
pub fn score_actions(e: &Expect, picked: &[String]) -> f64 {
    let Some(first) = picked.first() else { return 0.0 };
    let first_ok = if e.best.is_empty() || e.best.contains(first) { 0.5 } else { 0.0 };
    let good = picked.iter().filter(|p| e.good.contains(p) || e.best.contains(p)).count() as f64 / picked.len() as f64;
    let bad = picked.iter().filter(|p| e.bad.contains(p)).count() as f64;
    (first_ok + 0.5 * good - 0.5 * bad).clamp(0.0, 1.0)
}

fn mentions(text: &str, name: &str) -> bool {
    text.match_indices(name).any(|(i, _)| {
        let before = text[..i].chars().next_back();
        let after = text[i + name.len()..].chars().next();
        let word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        !word(before) && !word(after)
    })
}

pub fn score(board: &BoardSnapshot, e: &Expect, picked: &[String], text: &str) -> CaseScore {
    let names = if e.names.is_empty() { 1.0 } else { e.names.iter().filter(|n| mentions(text, n)).count() as f64 / e.names.len() as f64 };
    let invented = link_spans(board, text).iter().filter(|(_, l)| *l == Link::Unknown).count();
    CaseScore { action: score_actions(e, picked), names, invented }
}

/// The mean scores of one feature, over `cases` answers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct FeatureScore {
    pub cases: usize,
    pub action: f64,
    pub names: f64,
    /// Invented names per answer.
    pub invented: f64,
    /// Answers that failed (no reply, or an error).
    pub failed: usize,
}

/// One model's (or the templates') results.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelScores {
    pub model: String,
    /// By feature name; `drc_kicad` holds the DRC cases KiCad reports too.
    pub features: BTreeMap<String, FeatureScore>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_ms: Option<f64>,
    /// Mean time per answer, both steps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_per_s: Option<f64>,
    /// Decisions made without the schema, because the engine's grammar
    /// rejected the model's tokens.
    #[serde(default)]
    pub unconstrained: usize,
    /// Cases whose buttons code picked (the template's), as the viewer
    /// does; the action score is then the templates' own.
    #[serde(default)]
    pub code_picked: usize,
    /// Ask the board's questions (14.8), if the run had them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub questions: Option<QuestionScore>,
    /// Part-table drafting (14.8a), if the run had it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drafts: Option<DraftScore>,
    /// Placement goals (14.9), if the run had them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub places: Option<PlaceScore>,
}

/// `assistant-evals.json` (14.1, 14.10).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EvalReport {
    pub board: String,
    pub board_as_of: String,
    pub cases: usize,
    pub templates: ModelScores,
    pub models: Vec<ModelScores>,
}

impl EvalReport {
    pub fn model(&self, id: &str) -> Option<&ModelScores> {
        self.models.iter().find(|m| m.model == id)
    }
}

/// Score `replies` (by case ID) over `suite`; a case with no reply counts
/// as failed and scores 0.
pub fn score_suite(board: &BoardSnapshot, suite: &Suite, model: &str, replies: &BTreeMap<String, Reply>) -> ModelScores {
    let mut sums: BTreeMap<String, (FeatureScore, f64, f64, f64)> = BTreeMap::new();
    let (mut ms, mut tokens, mut gen_ms, mut answered) = (0.0, 0usize, 0.0, 0usize);
    for c in &suite.cases {
        let r = replies.get(&c.id);
        let failed = r.is_none_or(|r| r.error.is_some());
        let s = r.filter(|_| !failed).map_or_else(CaseScore::default, |r| score(board, &c.expect, &r.picked, &r.text));
        if let Some(r) = r.filter(|_| !failed) {
            ms += r.decide_ms + r.write_ms;
            gen_ms += r.write_ms;
            tokens += r.tokens;
            answered += 1;
        }
        let mut keys = vec![c.feature.name().to_string()];
        if c.kicad == Some(KicadCheck::Reported) {
            keys.push("drc_kicad".into());
        }
        for k in keys {
            let e = sums.entry(k).or_default();
            e.0.cases += 1;
            e.0.failed += usize::from(failed);
            e.1 += s.action;
            e.2 += s.names;
            e.3 += s.invented as f64;
        }
    }
    let features = sums
        .into_iter()
        .map(|(k, (f, a, n, i))| {
            let d = f.cases.max(1) as f64;
            (k, FeatureScore { action: a / d, names: n / d, invented: i / d, ..f })
        })
        .collect();
    let mode = |m: &str| replies.values().filter(|r| r.decide_mode.as_deref() == Some(m)).count();
    ModelScores {
        unconstrained: mode("free"),
        code_picked: mode("code"),
        questions: None,
        drafts: None,
        places: None,
        model: model.to_string(),
        features,
        load_ms: None,
        answer_ms: (answered > 0).then(|| ms / answered as f64),
        tokens_per_s: (gen_ms > 0.0).then(|| tokens as f64 / (gen_ms / 1000.0)),
    }
}

/// The templates' own answers, as replies.
pub fn template_replies(suite: &Suite) -> BTreeMap<String, Reply> {
    suite
        .cases
        .iter()
        .map(|c| (c.id.clone(), Reply { id: c.id.clone(), picked: c.template.action_ids.clone(), text: c.template.text.clone(), ..Reply::default() }))
        .collect()
}

// ----- Ask the board (14.8) ------------------------------------------------

/// A hand-written question, as `questions.json` holds it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Question {
    pub id: String,
    pub question: String,
    /// One query answers it; intent-first models are scored on these.
    pub single_intent: bool,
    /// For a single-intent question, the query types that answer it (any
    /// one); for the others, the types that together answer it (each).
    pub queries: Vec<String>,
    /// Names the calls must carry, as the board writes them (a net's full
    /// name, a part reference, `B.Cu`, a DRC kind).
    #[serde(default)]
    pub names: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

/// A question with both plan prompts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuestionCase {
    #[serde(flatten)]
    pub question: Question,
    /// Intent-first: one call.
    pub intent: Vec<ChatMessage>,
    pub intent_schema: Value,
    /// Planned: up to four calls.
    pub planned: Vec<ChatMessage>,
    pub planned_schema: Value,
}

impl QuestionCase {
    pub fn new(q: Question) -> Self {
        use super::ask::{plan_messages, plan_schema};
        use crate::assist::query::CALLS_MAX;
        let (intent, planned) = (plan_messages(&q.question, &[], 1), plan_messages(&q.question, &[], CALLS_MAX));
        Self { question: q, intent, intent_schema: plan_schema(1), planned, planned_schema: plan_schema(CALLS_MAX) }
    }
}

/// How a model planned Ask the board's questions.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QuestionScore {
    pub cases: usize,
    /// One call (intent-first) or up to four.
    pub calls_max: usize,
    /// Questions whose plan read, had one to four calls, and every call
    /// ran: the share of all questions.
    pub valid: f64,
    /// Single-intent questions: 1 for a right query with the right names,
    /// 0.5 for a right query only; the mean.
    pub intent: f64,
    pub single: usize,
    /// The other questions: the share of their query types and names the
    /// calls covered; the mean.
    pub coverage: f64,
    pub failed: usize,
}

/// A name as the board writes it: a part's reference, a net's full name, a
/// copper layer's KiCad name, or a DRC kind; else as given, lowercased.
pub fn canonical_name(board: &BoardSnapshot, name: &str) -> String {
    use crate::assist::query::{resolve_layer, resolve_net, resolve_part};
    let n = name.trim();
    if let Ok(r) = resolve_part(board, n) {
        return r;
    }
    if let Ok(id) = resolve_net(board, n) {
        return board.net_name(id).unwrap_or(n).to_string();
    }
    if let Ok(l) = resolve_layer(n) {
        return l.kicad_name().unwrap_or(n).to_string();
    }
    n.to_lowercase()
}

/// Score plans (by question ID: the model's reply, or an error) with the
/// queries run on `input`'s board.
pub fn score_questions(
    input: &crate::assist::query::QueryInput,
    questions: &[QuestionCase],
    replies: &BTreeMap<String, Result<String, String>>,
    calls_max: usize,
) -> QuestionScore {
    use crate::assist::query::{run, CALLS_MAX};
    let b = input.board;
    let mut s = QuestionScore { cases: questions.len(), calls_max, ..Default::default() };
    let (mut valid, mut intent, mut coverage, mut multi) = (0.0, 0.0, 0.0, 0usize);
    for qc in questions {
        let q = &qc.question;
        let calls = match replies.get(&q.id) {
            Some(Ok(reply)) => super::ask::read_plan(reply, calls_max).unwrap_or_default(),
            _ => {
                s.failed += 1;
                Vec::new()
            }
        };
        if !calls.is_empty() && calls.len() <= CALLS_MAX && calls.iter().all(|c| run(input, c).is_ok()) {
            valid += 1.0;
        }
        let names_of = |c: &crate::assist::query::QueryCall| -> Vec<String> { c.names.iter().map(|n| canonical_name(b, n)).collect() };
        let want: Vec<String> = q.names.iter().map(|n| canonical_name(b, n)).collect();
        if q.single_intent {
            s.single += 1;
            if let Some(c) = calls.first() {
                if q.queries.contains(&c.query) {
                    let got = names_of(c);
                    intent += if want.iter().all(|w| got.contains(w)) { 1.0 } else { 0.5 };
                }
            }
        } else {
            multi += 1;
            let got: Vec<String> = calls.iter().flat_map(names_of).collect();
            let types = q.queries.iter().filter(|t| calls.iter().any(|c| &c.query == *t)).count() as f64 / q.queries.len().max(1) as f64;
            let names = if want.is_empty() { 1.0 } else { want.iter().filter(|w| got.contains(w)).count() as f64 / want.len() as f64 };
            if !calls.is_empty() {
                coverage += (types + names) / 2.0;
            }
        }
    }
    s.valid = valid / s.cases.max(1) as f64;
    s.intent = intent / s.single.max(1) as f64;
    s.coverage = coverage / multi.max(1) as f64;
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expect() -> Expect {
        Expect {
            best: vec!["select_a".into(), "reroute:A".into()],
            good: vec!["centre".into(), "select_a".into(), "select_b".into(), "reroute:A".into()],
            bad: vec!["ripup:A".into()],
            names: vec!["U1".into(), "SDA".into()],
            by: rules(),
        }
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn action_scores_reward_a_good_first_pick_and_punish_wrong_ones() {
        let e = expect();
        assert_eq!(score_actions(&e, &s(&["reroute:A", "select_b"])), 1.0);
        assert_eq!(score_actions(&e, &s(&["centre", "select_a"])), 0.5);
        assert_eq!(score_actions(&e, &s(&["select_a", "ripup:A"])), 0.25);
        assert_eq!(score_actions(&e, &[]), 0.0);
        assert_eq!(score_actions(&e, &s(&["highlight:X"])), 0.0);
    }

    #[test]
    fn names_are_matched_as_whole_words_and_made_up_parts_are_counted() {
        let b = crate::demo::DemoBoardGenerator::new().board();
        let r = b.footprints.keys().next().unwrap().clone();
        let e = Expect { names: vec![r.clone()], ..Expect::default() };
        assert_eq!(score(&b, &e, &[], &format!("{r} is fine.")).names, 1.0);
        assert_eq!(score(&b, &e, &[], &format!("{r}9 is fine.")).names, 0.0);
        assert_eq!(score(&b, &e, &[], "Move U999 and R777.").invented, 2);
    }

    #[test]
    fn the_suite_scores_by_feature_and_missing_replies_fail() {
        let b = crate::demo::DemoBoardGenerator::new().board();
        let t = TemplateAnswer { text: "Look at U1.".into(), action_ids: s(&["select_a"]) };
        let mut c = Case::new("drc-1".into(), Feature::Drc, "Explain.".into(), Value::Null, vec![Choice { id: "select_a".into(), label: "Select".into(), effect: String::new() }], t, expect());
        c.kicad = Some(KicadCheck::Reported);
        let mut c2 = c.clone();
        c2.id = "part-1".into();
        c2.feature = Feature::Part;
        c2.kicad = None;
        let suite = Suite { board: "demo".into(), board_as_of: "today".into(), models: Vec::new(), cases: vec![c, c2], questions: Vec::new(), small_models: Vec::new(), drafts: Vec::new(), places: Vec::new() };
        let t = score_suite(&b, &suite, "templates", &template_replies(&suite));
        assert_eq!(t.features["drc"].action, 1.0);
        assert_eq!(t.features["drc_kicad"].cases, 1);
        let mut one = template_replies(&suite);
        one.remove("part-1");
        let m = score_suite(&b, &suite, "m", &one);
        assert_eq!((m.features["part"].failed, m.features["part"].action), (1, 0.0));
        assert!(suite.cases[0].write[1].content.contains(super::super::BUTTONS_SLOT));
    }

    #[test]
    fn plans_score_on_valid_calls_the_right_query_and_names() {
        use crate::assist::query::QueryInput;
        use crate::assist::AssistContext;
        let board = crate::demo::DemoBoardGenerator::new().board();
        let ratsnest = crate::ratsnest::compute_ratsnest(&board);
        let ctx = AssistContext { net_classes: crate::NetClass::defaults(), default_clearance_mm: 0.2, kicad_linked: false };
        let cfg = crate::placement::DecouplingConfig::default();
        let input = QueryInput { board: &board, ctx: &ctx, ratsnest: &ratsnest, drc: &[], decoupling: &cfg, part_rules: &[], blockers: None };
        let r = board.footprints.keys().next().unwrap().clone();
        let q = |id: &str, single, queries: &[&str], names: &[&str]| {
            QuestionCase::new(Question { id: id.into(), question: "?".into(), single_intent: single, queries: s(queries), names: s(names), note: String::new() })
        };
        let qs = vec![q("a", true, &["part_info"], &[&r]), q("b", true, &["unrouted"], &[]), q("c", false, &["placement_score", "overlaps"], &[])];
        let mut replies = BTreeMap::new();
        // Right query, name in another case: full marks.
        replies.insert("a".to_string(), Ok(format!(r#"{{"query":"part_info","names":["{}"]}}"#, r.to_lowercase())));
        // A made-up part: the call is invalid, but the query type is right.
        replies.insert("b".to_string(), Ok(r#"{"query":"unrouted","names":["ZZ999"]}"#.to_string()));
        replies.insert("c".to_string(), Err("out of memory".into()));
        let sc = score_questions(&input, &qs, &replies, 1);
        assert_eq!((sc.cases, sc.single, sc.failed), (3, 2, 1));
        assert!((sc.valid - 1.0 / 3.0).abs() < 1e-9, "{}", sc.valid);
        assert!((sc.intent - 1.0).abs() < 1e-9, "{}", sc.intent);
        assert_eq!(sc.coverage, 0.0);
        // Planned: both types covered.
        replies.insert("c".to_string(), Ok(r#"{"calls":[{"query":"placement_score","names":[]},{"query":"overlaps","names":[]}]}"#.to_string()));
        let sc = score_questions(&input, &qs, &replies, 4);
        assert_eq!(sc.coverage, 1.0);
        assert!((sc.valid - 2.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn drafts_score_by_kind_rail_and_page() {
        use crate::assist::datasheet::Sentence;
        let sentences = vec![
            Sentence { n: 1, page: 401, text: "The two DVDD pins should be decoupled with a 100nF capacitor.".into() },
            Sentence { n: 2, page: 402, text: "ADC_AVDD should be decoupled with a 100nF capacitor.".into() },
        ];
        let spec = DraftSpec {
            id: "draft:x".into(),
            file: "x.pdf".into(),
            reference: "U1".into(),
            expect: vec![
                ExpectedRule { kind: "caps_per_pin".into(), rail: "DVDD".into(), page: 401 },
                ExpectedRule { kind: "caps_per_pin".into(), rail: "ADC_AVDD".into(), page: 402 },
            ],
            note: String::new(),
        };
        let case = DraftCase { spec, sentences, sources_shown: vec![true, true], names: vec![], supply: vec![], calls: vec![], schema: serde_json::json!({}) };
        let mut replies = BTreeMap::new();
        // The model put ADC_AVDD's rule on the DVDD sentence: the wrong page.
        replies.insert(
            "draft:x#1".to_string(),
            Ok(r#"{"rules":[{"kind":"caps_per_pin","rail":"DVDD","count":1},{"kind":"caps_per_pin","rail":"ADC_AVDD","count":1}]}"#.to_string()),
        );
        replies.insert("draft:x#2".to_string(), Ok(r#"{"rules":[]}"#.to_string()));
        let s = score_drafts(std::slice::from_ref(&case), &replies);
        assert_eq!((s.expected, s.found, s.rules, s.others, s.failed), (2, 1, 2, 1, 0));
        assert_eq!(s.recall, 0.5);
        let s = score_drafts(&[case], &BTreeMap::new());
        assert_eq!((s.found, s.failed), (0, 1));
    }
}
