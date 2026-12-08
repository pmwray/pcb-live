//! Part requirement tables in the viewer (SPEC 14.8a).
//!
//! Tables are kept per board (by board name) with the viewer's saved
//! state, so they live in browser storage on the web, and export to and
//! import from the board's sidecar file, `<board>.pcblive.json`. The DRC
//! checks their confirmed rows.
//!
//! **Drafting from a datasheet** (web only): a PDF dropped on a selected
//! part (or picked with **Add datasheet…**) is read by pdf.js
//! (`datasheet.js`), split into sections and ranked by keywords, then by
//! meaning with the embedding model (`Embed`). The top sections' rule-like
//! sentences go to the model, numbered; it drafts rules citing them, and
//! code fills in each row's quote and page. Rows start unconfirmed.

use std::collections::BTreeMap;

use pcb_core::assist::datasheet::{self, Page, Section, Sentence};
use pcb_core::assist::pinout;
use pcb_core::assistant::draft::{self, SENTENCE_RULES_MAX};
use pcb_core::assistant::{ModelRequest, ModelResponse, RequestId};
use pcb_core::model::Footprint;
use pcb_core::part_rules::{with_pin_names, PartRule, PartRules, PinMap, Sidecar};
use serde::Deserialize;
use serde_json::Value;

use crate::jobs::{Picked, Poll, Task};
use crate::state::ViewerState;

/// What `datasheet.js` sends back.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum DatasheetMsg {
    Progress { request_id: u32, text: String },
    Pages { request_id: u32, key: String, name: String, pages: Vec<Page>, index: Option<Value> },
    Missing { request_id: u32, key: String },
    Error { request_id: u32, message: String },
}

/// The link to `datasheet.js` (a stand-in on the desktop and in tests).
pub trait DatasheetLink {
    fn read(&mut self, request_id: u32, key: &str, name: &str, bytes: &[u8]);
    fn save_index(&mut self, key: &str, json: &str);
    fn poll(&mut self) -> Vec<DatasheetMsg>;
}

/// The desktop has no pdf.js: every read says so.
#[cfg(not(target_arch = "wasm32"))]
pub struct NoDatasheets(Vec<DatasheetMsg>);

#[cfg(not(target_arch = "wasm32"))]
impl DatasheetLink for NoDatasheets {
    fn read(&mut self, request_id: u32, _key: &str, _name: &str, _bytes: &[u8]) {
        self.0.push(DatasheetMsg::Error { request_id, message: "Reading datasheets needs the web viewer.".into() });
    }
    fn save_index(&mut self, _key: &str, _json: &str) {}
    fn poll(&mut self) -> Vec<DatasheetMsg> {
        std::mem::take(&mut self.0)
    }
}

pub fn link(ctx: Option<egui::Context>) -> Box<dyn DatasheetLink> {
    #[cfg(target_arch = "wasm32")]
    return Box::new(web::WebDatasheets::new(ctx));
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = ctx;
        Box::new(NoDatasheets(Vec::new()))
    }
}

/// Where a draft is.
#[derive(Debug, Clone, PartialEq)]
pub enum DraftStage {
    Reading(u32),
    /// Ranking the keyword candidates by meaning.
    Ranking(RequestId),
    /// Waiting for the assistant model's download.
    WaitingForModel,
    /// Drafting from sentence `next` (an index into `sentences`).
    Drafting(RequestId),
    Done,
    Failed,
}

/// A datasheet being read and drafted from, for one part.
#[derive(Debug, Clone)]
pub struct Draft {
    pub reference: String,
    /// The table's key: the part's value (its part number).
    pub key: String,
    pub file: String,
    pub stage: DraftStage,
    /// What is happening, or what happened.
    pub status: String,
    pub sections: Vec<Section>,
    pub candidates: Vec<usize>,
    pub sentences: Vec<Sentence>,
    /// How the sections were ranked.
    pub ranked_by: String,
    /// The sentence being drafted from, and the rules so far.
    pub next: usize,
    pub drafted: Vec<PartRule>,
    /// Sentences the model failed on.
    pub errors: usize,
    /// Datasheet supply names the model read as the board names them
    /// (`VDDIOx` as `VDDIO2`).
    pub renamed: Vec<(String, String)>,
    /// Pin names from the datasheet's pinout table, when the part fits
    /// one of its columns.
    pub pins: Option<PinMap>,
    pub added: usize,
    pub by: String,
}

impl Draft {
    pub fn working(&self) -> bool {
        !matches!(self.stage, DraftStage::Done | DraftStage::Failed)
    }
}

/// Shown when drafting has no model.
pub const NEEDS_MODEL: &str = "Drafting rules from a datasheet needs the assistant model: it reads the datasheet's sentences and turns them into rules. \
Rows can still be added and edited by hand.";

/// The meaning index kept with a datasheet: the embedding of each section
/// ranked, by its text, and of the queries.
#[derive(Debug, Clone, Default, serde::Serialize, Deserialize)]
struct MeaningIndex {
    sections: BTreeMap<String, Vec<f32>>,
    queries: Vec<Vec<f32>>,
}

/// The part tables, and a draft in progress.
pub struct PartTables {
    /// Per board name.
    pub by_board: BTreeMap<String, Vec<PartRules>>,
    pub draft: Option<Draft>,
    pub link: Box<dyn DatasheetLink>,
    next_id: u32,
    /// A datasheet or sidecar being read from a dialog or a drop.
    pub picking: Option<(PickKind, Picked)>,
    pub saving: Option<Task<Result<Option<String>, String>>>,
    /// The Inspector row being edited.
    pub editing: Option<crate::rules_panel::RuleEdit>,
    /// Meaning indices, by datasheet key.
    index_cache: BTreeMap<String, MeaningIndex>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PickKind {
    /// A datasheet for this part.
    Datasheet(String),
    Sidecar,
}

impl PartTables {
    pub fn new(by_board: BTreeMap<String, Vec<PartRules>>, link: Box<dyn DatasheetLink>) -> Self {
        Self { by_board, draft: None, link, next_id: 0, picking: None, saving: None, editing: None, index_cache: BTreeMap::new() }
    }

    fn id(&mut self) -> u32 {
        self.next_id += 1;
        self.next_id
    }
}

impl ViewerState {
    /// The board the tables belong to: its name.
    pub fn rules_board(&self) -> String {
        let n = self.history.head().board.board_name.trim();
        if n.is_empty() { "untitled".into() } else { n.to_string() }
    }

    /// This board's tables.
    pub fn part_rules(&self) -> &[PartRules] {
        self.tables.by_board.get(&self.rules_board()).map_or(&[], Vec::as_slice)
    }

    pub fn part_rules_mut(&mut self) -> &mut Vec<PartRules> {
        let b = self.rules_board();
        self.tables.by_board.entry(b).or_default()
    }

    /// The tables changed: a DRC report on screen is run again, so its
    /// part-rule markers follow.
    pub fn rules_changed(&mut self, time: f64) {
        self.part_rules_mut().retain(|t| !t.rules.is_empty() || t.source.is_some());
        if self.history.state().meta.drc.is_some() && !self.drc_running() {
            self.run_drc(time);
        }
    }

    /// The sidecar file's name and text for this board.
    pub fn sidecar(&self) -> (String, String) {
        let s = Sidecar { part_rules: self.part_rules().to_vec(), ..Default::default() };
        let text = serde_json::to_string_pretty(&s).unwrap_or_default();
        (pcb_core::part_rules::sidecar_name(&format!("{}.kicad_pcb", self.rules_board())), text)
    }

    pub fn export_sidecar(&mut self) {
        if self.tables.saving.is_none() {
            let (name, text) = self.sidecar();
            self.tables.saving = Some(crate::jobs::save_text(self.egui_ctx.clone(), name, text));
        }
    }

    /// Merge a sidecar's tables into this board's: rows already there (same
    /// table, same rule) are kept as they are.
    pub fn import_sidecar(&mut self, time: f64, name: &str, bytes: &[u8]) {
        let parsed = std::str::from_utf8(bytes).map_err(|e| e.to_string()).and_then(|t| serde_json::from_str::<Sidecar>(t).map_err(|e| e.to_string()));
        match parsed {
            Ok(s) => {
                let mut added = 0;
                for t in s.part_rules {
                    added += self.merge_rules(&t.reference_or_value, t.source.clone(), t.rules);
                }
                self.notice(time, format!("{name}: {added} part rule(s) added"), false);
                self.rules_changed(time);
            }
            Err(e) => self.notice(time, format!("{name} is not a pcb-live sidecar file: {e}"), true),
        }
    }

    /// Add rules to the table `key` ([`draft::merge`]); how many were added
    /// or made more exact.
    fn merge_rules(&mut self, key: &str, source: Option<String>, rules: Vec<PartRule>) -> usize {
        let tables = self.part_rules_mut();
        let i = match tables.iter().position(|t| t.reference_or_value.eq_ignore_ascii_case(key)) {
            Some(i) => i,
            None => {
                tables.push(PartRules { reference_or_value: key.to_string(), rules: Vec::new(), source: None, pins: None });
                tables.len() - 1
            }
        };
        let t = &mut tables[i];
        if t.source.is_none() {
            t.source = source;
        }
        // A rule the table covers is left out; one that covers unconfirmed
        // rows replaces them (confirmed rows are the user's and stay).
        draft::merge(&mut t.rules, rules)
    }

    /// Ask for a datasheet for `reference`, or for a sidecar file.
    pub fn pick(&mut self, kind: PickKind) {
        if self.tables.picking.is_some() {
            return;
        }
        let task = match &kind {
            PickKind::Datasheet(_) => crate::jobs::pick_file(self.egui_ctx.clone(), "PDF datasheet", &["pdf"], "Add a datasheet"),
            PickKind::Sidecar => crate::jobs::pick_file(self.egui_ctx.clone(), "pcb-live sidecar", &["json"], "Import part tables"),
        };
        self.tables.picking = Some((kind, task));
    }

    /// A PDF or sidecar dropped on the window: `true` if it was one.
    pub fn drop_rules_file(&mut self, time: f64, f: &egui::DroppedFileHandle) -> bool {
        let name = f.path().file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        let kind = if name.ends_with(".pdf") {
            let Some(r) = self.selection.footprint.clone() else {
                self.notice(time, "Select the part the datasheet is for, then drop it again", true);
                return true;
            };
            PickKind::Datasheet(r)
        } else if name.ends_with(".pcblive.json") {
            PickKind::Sidecar
        } else {
            return false;
        };
        if self.tables.picking.is_none() {
            self.tables.picking = Some((kind, crate::jobs::read_dropped_bytes(f.clone(), self.egui_ctx.clone())));
        }
        true
    }

    /// Start reading a datasheet for `reference`.
    pub fn read_datasheet(&mut self, reference: &str, file: &str, bytes: &[u8]) {
        let Some(fp) = self.history.head().board.footprints.get(reference) else { return };
        let key = if fp.value.trim().is_empty() { reference.to_string() } else { fp.value.trim().to_string() };
        self.cancel_draft();
        let id = self.tables.id();
        self.tables.link.read(id, &key, file, bytes);
        self.tables.draft = Some(Draft {
            reference: reference.to_string(),
            key,
            file: file.to_string(),
            stage: DraftStage::Reading(id),
            status: format!("Reading {file}…"),
            sections: Vec::new(),
            candidates: Vec::new(),
            sentences: Vec::new(),
            ranked_by: String::new(),
            next: 0,
            drafted: Vec::new(),
            errors: 0,
            renamed: Vec::new(),
            pins: None,
            added: 0,
            by: String::new(),
        });
    }

    pub fn cancel_draft(&mut self) {
        if let Some(DraftStage::Ranking(id) | DraftStage::Drafting(id)) = self.tables.draft.as_ref().map(|d| d.stage.clone()) {
            self.assistant.send(ModelRequest::Cancel { request_id: id });
        }
        if self.tables.draft.as_ref().is_some_and(|d| d.stage == DraftStage::WaitingForModel) {
            self.assistant.pending = None;
        }
        self.tables.draft = None;
    }

    fn fail_draft(&mut self, why: impl Into<String>) {
        if let Some(d) = self.tables.draft.as_mut() {
            d.stage = DraftStage::Failed;
            d.status = why.into();
        }
    }

    /// Per frame: dialogs, drops, saves and datasheet messages.
    pub(crate) fn pump_rules(&mut self, time: f64) {
        if let Some((kind, task)) = self.tables.picking.as_mut() {
            match task.poll() {
                Poll::Pending => {}
                Poll::Ready(r) => {
                    let kind = kind.clone();
                    self.tables.picking = None;
                    match r {
                        None => {}
                        Some(Err(e)) => self.notice(time, e, true),
                        Some(Ok((name, bytes))) => match kind {
                            PickKind::Datasheet(r) => self.read_datasheet(&r, &name, &bytes),
                            PickKind::Sidecar => self.import_sidecar(time, &name, &bytes),
                        },
                    }
                }
                Poll::Failed(e) => {
                    self.tables.picking = None;
                    self.notice(time, e, true);
                }
            }
        }
        if let Some(task) = self.tables.saving.as_mut() {
            match task.poll() {
                Poll::Pending => {}
                Poll::Ready(r) => {
                    self.tables.saving = None;
                    match r {
                        Ok(Some(to)) => self.notice(time, format!("Part tables saved to {to}"), false),
                        Ok(None) => {}
                        Err(e) => self.notice(time, format!("The part tables were not saved: {e}"), true),
                    }
                }
                Poll::Failed(e) => {
                    self.tables.saving = None;
                    self.notice(time, e, true);
                }
            }
        }
        for m in self.tables.link.poll() {
            self.on_datasheet_msg(m);
        }
    }

    fn on_datasheet_msg(&mut self, m: DatasheetMsg) {
        let Some(DraftStage::Reading(id)) = self.tables.draft.as_ref().map(|d| d.stage.clone()) else { return };
        match m {
            DatasheetMsg::Progress { request_id, text } if request_id == id => {
                if let Some(d) = self.tables.draft.as_mut() {
                    d.status = text;
                }
            }
            DatasheetMsg::Error { request_id, message } if request_id == id => self.fail_draft(message),
            DatasheetMsg::Missing { request_id, .. } if request_id == id => self.fail_draft("No datasheet is kept for this part yet."),
            DatasheetMsg::Pages { request_id, key, pages, index, .. } if request_id == id => {
                if let Some(ix) = index.and_then(|v| serde_json::from_value::<MeaningIndex>(v).ok()) {
                    self.tables.index_cache.insert(key, ix);
                }
                self.rank_datasheet(&pages);
            }
            _ => {}
        }
    }

    /// Split and rank by keywords; then by meaning, from the kept index or
    /// the embedding model.
    fn rank_datasheet(&mut self, pages: &[Page]) {
        let pins = {
            let board = &self.history.head().board;
            let fp = self.tables.draft.as_ref().and_then(|d| board.footprints.get(&d.reference));
            fp.zip(pinout::read_pinout(pages)).and_then(|(fp, t)| pinout::pin_map(board, fp, &t))
        };
        if let Some(d) = self.tables.draft.as_mut() {
            d.pins = pins;
        }
        let sections = datasheet::split_sections(pages);
        let mut candidates = datasheet::rank_by_keywords(&sections);
        candidates.truncate(datasheet::EMBED_CANDIDATES);
        let Some(d) = self.tables.draft.as_mut() else { return };
        if candidates.is_empty() {
            d.stage = DraftStage::Failed;
            d.status = format!(
                "{} pages read, but no section mentions decoupling, bypass caps, supplies or strapping pins.",
                pages.len()
            );
            return;
        }
        d.status = format!("{} pages, {} sections; ranking the best {} by meaning…", pages.len(), sections.len(), candidates.len());
        d.sections = sections;
        d.candidates = candidates;
        let key = d.key.clone();
        // The kept index answers if it has every candidate.
        if let Some(ix) = self.tables.index_cache.get(&key) {
            let d = self.tables.draft.as_ref().expect("draft");
            let vecs: Option<Vec<Vec<f32>>> = d.candidates.iter().map(|i| ix.sections.get(&d.sections[*i].embed_text()).cloned()).collect();
            if let (Some(mut v), false) = (vecs, ix.queries.is_empty()) {
                v.extend(ix.queries.iter().cloned());
                self.ranked(v, "keywords and meaning (kept index)".into());
                return;
            }
        }
        let texts: Vec<String> = {
            let d = self.tables.draft.as_ref().expect("draft");
            d.candidates.iter().map(|i| d.sections[*i].embed_text()).chain(datasheet::MEANING_QUERIES.iter().map(|q| q.to_string())).collect()
        };
        let id = self.assistant.id();
        self.assistant.send(ModelRequest::Embed { request_id: id, texts });
        if let Some(d) = self.tables.draft.as_mut() {
            d.stage = DraftStage::Ranking(id);
            d.status.push_str(" (the first time, this downloads a 23 MB embedding model)");
        }
    }

    /// Ranking is done (`vectors` empty: by keywords only); pick the
    /// sentences and draft.
    fn ranked(&mut self, vectors: Vec<Vec<f32>>, ranked_by: String) {
        let Some(d) = self.tables.draft.as_mut() else { return };
        let order = if vectors.is_empty() { d.candidates.clone() } else { datasheet::rank_by_meaning(&d.sections, &d.candidates, &vectors) };
        d.sentences = datasheet::draft_sentences(&d.sections, &order);
        d.ranked_by = ranked_by;
        if d.sentences.is_empty() {
            d.stage = DraftStage::Failed;
            d.status = "The best sections have no sentence that states a rule.".into();
            return;
        }
        self.run_draft();
    }

    /// Send the request for the next sentence, wait for the model, or
    /// finish.
    fn run_draft(&mut self) {
        let Some(d) = self.tables.draft.as_ref() else { return };
        if d.next >= d.sentences.len() {
            self.finish_draft();
            return;
        }
        let board = &self.history.head().board;
        let Some(fp) = self.draft_part() else {
            self.fail_draft("The part is no longer on the board.");
            return;
        };
        let fp = &fp;
        let (supply, nets) = (draft::supply_pins(board, fp), draft::supply_nets(board, fp));
        let messages = draft::sentence_messages(&format!("{} ({})", d.key, d.reference), &supply, &nets, &d.sentences[d.next]);
        let pins: Vec<String> = supply.into_iter().map(|(p, _)| p).collect();
        let (_, renamed) = draft::for_part(&d.sentences[d.next].text, &pins, &nets);
        let (k, n) = (d.next + 1, d.sentences.len());
        if let Some(d) = self.tables.draft.as_mut() {
            for r in renamed {
                if !d.renamed.contains(&r) {
                    d.renamed.push(r);
                }
            }
        }
        let Some(name) = self.assistant.ready_name() else {
            if self.assistant.loading() || self.assistant.should_ask() {
                self.assistant.asking = !self.assistant.loading();
                if let Some(d) = self.tables.draft.as_mut() {
                    d.stage = DraftStage::WaitingForModel;
                    d.status = format!("{n} sentences picked; waiting for the assistant model…");
                }
            } else {
                self.fail_draft(NEEDS_MODEL);
            }
            return;
        };
        let id = self.assistant.id();
        self.assistant.send(ModelRequest::Decide { request_id: id, messages, schema: draft::sentence_schema(), max: SENTENCE_RULES_MAX });
        if let Some(d) = self.tables.draft.as_mut() {
            d.stage = DraftStage::Drafting(id);
            d.by = name.to_string();
            d.status = format!("Drafting: sentence {k} of {n}, {} rule(s) so far…", d.drafted.len());
        }
    }

    /// The draft's part, its unnamed pads named from the datasheet's
    /// pinout table, or else from the pin names its table keeps.
    fn draft_part(&self) -> Option<Footprint> {
        let d = self.tables.draft.as_ref()?;
        let fp = self.history.head().board.footprints.get(&d.reference)?;
        let kept = self.part_rules().iter().filter(|t| t.applies_to(fp)).find_map(|t| t.pins.as_ref());
        Some(with_pin_names(fp, d.pins.as_ref().or(kept)).into_owned())
    }

    /// Every sentence is read: the rules go into the table, unconfirmed.
    fn finish_draft(&mut self) {
        let Some(d) = self.tables.draft.clone() else { return };
        let n = d.drafted.len();
        let added = self.merge_rules(&d.key, Some(d.file.clone()), d.drafted);
        if let Some(pins) = d.pins.clone() {
            if let Some(t) = self.part_rules_mut().iter_mut().find(|t| t.reference_or_value.eq_ignore_ascii_case(&d.key)) {
                t.pins = Some(pins);
            }
        }
        let mut notes = if d.errors > 0 { format!(" The model failed on {} sentence(s).", d.errors) } else { String::new() };
        if let Some(p) = &d.pins {
            notes.push_str(&format!(" Pin names for {} pads from {}.", p.names.len(), p.from));
        }
        if !d.renamed.is_empty() {
            let pairs: Vec<String> = d.renamed.iter().map(|(from, to)| format!("{from} as {to}")).collect();
            notes.push_str(&format!(" Read the datasheet's {}.", pairs.join(", ")));
        }
        if let Some(d) = self.tables.draft.as_mut() {
            d.stage = DraftStage::Done;
            d.added = added;
            d.status = match (n, added) {
                (0, _) => format!("The model found no rule in the {} sentences.{notes}", d.sentences.len()),
                (n, a) if a < n => format!("{a} rule(s) drafted ({} already in the table). Check each against its quote, then confirm it.{notes}", n - a),
                (_, a) => format!("{a} rule(s) drafted. Check each against its quote, then confirm it.{notes}"),
            };
        }
    }

    /// The model loaded: a waiting draft goes on.
    pub(crate) fn run_pending_draft(&mut self) {
        if self.tables.draft.as_ref().is_some_and(|d| d.stage == DraftStage::WaitingForModel) {
            self.run_draft();
        }
    }

    /// The model won't come.
    pub(crate) fn drop_pending_draft(&mut self) {
        if self.tables.draft.as_ref().is_some_and(|d| d.stage == DraftStage::WaitingForModel) {
            self.fail_draft(NEEDS_MODEL);
        }
    }

    /// A model response for the draft; `true` if it was one.
    pub(crate) fn on_draft_response(&mut self, r: &ModelResponse) -> bool {
        let Some(stage) = self.tables.draft.as_ref().map(|d| d.stage.clone()) else { return false };
        match (r, stage) {
            (ModelResponse::Embedded { request_id, vectors }, DraftStage::Ranking(id)) if *request_id == id => {
                self.keep_index(vectors);
                self.ranked(vectors.clone(), "keywords and meaning".into());
            }
            (ModelResponse::Error { request_id: Some(request_id), message }, DraftStage::Ranking(id)) if *request_id == id => {
                self.ranked(Vec::new(), format!("keywords only (the embedding model failed: {message})"));
            }
            (ModelResponse::Decision { request_id, json, .. }, DraftStage::Drafting(id)) if *request_id == id => {
                let board = &self.history.head().board;
                let (names, supply) = self.draft_part().map(|fp| (draft::part_names(board, &fp), draft::supply_names(board, &fp))).unwrap_or_default();
                if let Some(d) = self.tables.draft.as_mut() {
                    // Code's rules from the sentence first; the model's (none
                    // from an unreadable reply) add to them or make them exact.
                    let s = &d.sentences[d.next];
                    let mut rules = draft::text_rules(s, &names, &supply);
                    rules.extend(draft::read_sentence(json, s, &names, &supply).unwrap_or_default());
                    draft::merge(&mut d.drafted, rules);
                    d.next += 1;
                }
                self.run_draft();
            }
            (ModelResponse::Error { request_id: Some(request_id), .. }, DraftStage::Drafting(id)) if *request_id == id => {
                let board = &self.history.head().board;
                let (names, supply) = self.draft_part().map(|fp| (draft::part_names(board, &fp), draft::supply_names(board, &fp))).unwrap_or_default();
                if let Some(d) = self.tables.draft.as_mut() {
                    let rules = draft::text_rules(&d.sentences[d.next], &names, &supply);
                    draft::merge(&mut d.drafted, rules);
                    d.errors += 1;
                    d.next += 1;
                }
                self.run_draft();
            }
            _ => return false,
        }
        true
    }

    /// Keep the candidates' and queries' vectors with the datasheet.
    fn keep_index(&mut self, vectors: &[Vec<f32>]) {
        let Some(d) = self.tables.draft.as_ref() else { return };
        let n = d.candidates.len();
        if vectors.len() != n + datasheet::MEANING_QUERIES.len() {
            return;
        }
        let ix = self.tables.index_cache.entry(d.key.clone()).or_default();
        for (k, i) in d.candidates.iter().enumerate() {
            ix.sections.insert(d.sections[*i].embed_text(), vectors[k].clone());
        }
        ix.queries = vectors[n..].to_vec();
        if let Ok(json) = serde_json::to_string(ix) {
            let key = d.key.clone();
            self.tables.link.save_index(&key, &json);
        }
    }
}

/// Download `text` as a file (web).
#[cfg(target_arch = "wasm32")]
pub fn web_download(name: &str, text: &str) -> Result<(), String> {
    web::download(name, text).map_err(|e| format!("{e:?}"))
}

#[cfg(target_arch = "wasm32")]
mod web {
    //! The link to `datasheet.js`.

    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    use wasm_bindgen::prelude::*;

    use super::{DatasheetLink, DatasheetMsg};

    #[wasm_bindgen]
    extern "C" {
        #[wasm_bindgen(catch, js_namespace = pcbDatasheet, js_name = read)]
        fn datasheet_read(request_id: u32, key: &str, name: &str, bytes: &[u8]) -> Result<(), JsValue>;
        #[wasm_bindgen(catch, js_namespace = pcbDatasheet, js_name = saveIndex)]
        fn datasheet_save_index(key: &str, json: &str) -> Result<(), JsValue>;
        #[wasm_bindgen(catch, js_namespace = pcbDatasheet, js_name = listen)]
        fn datasheet_listen(f: &Closure<dyn FnMut(String)>) -> Result<(), JsValue>;
        #[wasm_bindgen(catch, js_namespace = pcbDatasheet, js_name = download)]
        pub fn download(name: &str, text: &str) -> Result<(), JsValue>;
    }

    pub struct WebDatasheets {
        inbox: Rc<RefCell<VecDeque<String>>>,
        out: Vec<DatasheetMsg>,
        _listener: Option<Closure<dyn FnMut(String)>>,
    }

    impl WebDatasheets {
        pub fn new(ctx: Option<egui::Context>) -> Self {
            let inbox: Rc<RefCell<VecDeque<String>>> = Rc::default();
            let sink = inbox.clone();
            let listener = Closure::<dyn FnMut(String)>::new(move |text: String| {
                sink.borrow_mut().push_back(text);
                if let Some(c) = ctx.as_ref() {
                    c.request_repaint();
                }
            });
            let ok = datasheet_listen(&listener).is_ok();
            Self { inbox, out: Vec::new(), _listener: ok.then_some(listener) }
        }
    }

    impl DatasheetLink for WebDatasheets {
        fn read(&mut self, request_id: u32, key: &str, name: &str, bytes: &[u8]) {
            if let Err(e) = datasheet_read(request_id, key, name, bytes) {
                self.out.push(DatasheetMsg::Error { request_id, message: format!("the page has no datasheet reader ({e:?})") });
            }
        }
        fn save_index(&mut self, key: &str, json: &str) {
            let _ = datasheet_save_index(key, json);
        }
        fn poll(&mut self) -> Vec<DatasheetMsg> {
            let mut v = std::mem::take(&mut self.out);
            for text in self.inbox.borrow_mut().drain(..) {
                match serde_json::from_str(&text) {
                    Ok(m) => v.push(m),
                    Err(e) => web_sys::console::error_1(&format!("the datasheet reader sent a bad message: {e}").into()),
                }
            }
            v
        }
    }
}

#[cfg(test)]
pub mod fake {
    //! A scripted datasheet reader for tests.

    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    #[derive(Default)]
    pub struct Script {
        pub reads: Vec<(u32, String, String)>,
        pub replies: Vec<DatasheetMsg>,
    }

    pub struct FakeDatasheets(pub Rc<RefCell<Script>>);

    impl DatasheetLink for FakeDatasheets {
        fn read(&mut self, request_id: u32, key: &str, name: &str, _bytes: &[u8]) {
            self.0.borrow_mut().reads.push((request_id, key.into(), name.into()));
        }
        fn save_index(&mut self, _key: &str, _json: &str) {}
        fn poll(&mut self) -> Vec<DatasheetMsg> {
            std::mem::take(&mut self.0.borrow_mut().replies)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::fake::{FakeDatasheets, Script};
    use super::*;
    use crate::assist::tests::{reply, with_fake_model};

    type Model = Rc<RefCell<crate::assistant::fake::Script>>;

    fn setup() -> (ViewerState, Model, Rc<RefCell<Script>>, String) {
        let (mut st, model) = with_fake_model();
        let sheets = Rc::new(RefCell::new(Script::default()));
        st.tables.link = Box::new(FakeDatasheets(sheets.clone()));
        let r = st.history.head().board.footprints.values().find(|f| f.pads.len() >= 3).unwrap().reference.clone();
        (st, model, sheets, r)
    }

    fn pages() -> Vec<Page> {
        vec![
            Page { page: 3, text: "1 Pin Functions
The chip has many pins that do things.".into() },
            Page {
                page: 9,
                text: "8 Power Supply Recommendations
Each VDD pin should have a 100 nF bypass capacitor placed close to the pin. A 10 µF capacitor should be placed on the supply.".into(),
            },
        ]
    }

    fn sent_last(model: &Model) -> ModelRequest {
        model.borrow().sent.last().cloned().expect("a request")
    }

    #[test]
    fn a_datasheet_is_read_ranked_and_drafted_into_unconfirmed_rows() {
        let (mut st, model, sheets, r) = setup();
        st.read_datasheet(&r, "chip.pdf", b"%PDF");
        let (id, key, _) = sheets.borrow().reads[0].clone();
        assert_eq!(key, st.history.head().board.footprints[&r].value.trim());
        sheets.borrow_mut().replies.push(DatasheetMsg::Pages { request_id: id, key, name: "chip.pdf".into(), pages: pages(), index: None });
        st.pump_rules(0.0);
        // Ranked by meaning next.
        let ModelRequest::Embed { request_id, texts } = sent_last(&model) else { panic!("expected Embed") };
        let n = texts.len() - datasheet::MEANING_QUERIES.len();
        assert!(n >= 1 && texts[0].contains("bypass capacitor"));
        reply(&model, ModelResponse::Embedded { request_id, vectors: vec![vec![1.0, 0.0]; texts.len()] });
        st.pump_assistant(1.0);
        // No model yet: the download is offered and the draft waits.
        let d = st.tables.draft.clone().unwrap();
        assert_eq!(d.stage, DraftStage::WaitingForModel);
        assert_eq!(d.ranked_by, "keywords and meaning");
        assert!(st.assistant.asking);
        assert_eq!(d.sentences[0].page, 9);
        st.assistant.load();
        let model_id = st.assistant.model_id.clone();
        reply(&model, ModelResponse::Loaded { model_id, load_ms: 1.0 });
        st.pump_assistant(2.0);
        // One request per sentence.
        let n = st.tables.draft.as_ref().unwrap().sentences.len();
        assert_eq!(n, 2, "{:?}", st.tables.draft.as_ref().unwrap().sentences);
        let ModelRequest::Decide { request_id, messages, .. } = sent_last(&model) else { panic!("expected Decide") };
        assert!(messages[1].content.contains("(page 9):\n\"Each VDD pin should have a 100 nF bypass capacitor"));
        // A rail on the part: drafted rules must name the part's pins or nets.
        let rail = {
            let b = &st.history.head().board;
            let names = draft::part_names(b, &b.footprints[&r]);
            names.into_iter().find(|n| n.chars().any(|c| c.is_alphabetic())).expect("a named pin or net")
        };
        let json = format!(r#"{{"rules":[{{"kind":"caps_per_pin","rail":"{rail}","count":1,"value":"100nF"}},{{"kind":"strap_pin","pin":"{rail}"}}]}}"#);
        reply(&model, ModelResponse::Decision { request_id, json, probabilities: None });
        st.pump_assistant(3.0);
        assert!(st.tables.draft.as_ref().unwrap().status.starts_with("Drafting: sentence 2 of 2, 1 rule(s)"));
        let ModelRequest::Decide { request_id, .. } = sent_last(&model) else { panic!("expected Decide") };
        reply(&model, ModelResponse::Error { request_id: Some(request_id), message: "lost".into() });
        st.pump_assistant(4.0);
        let d = st.tables.draft.clone().unwrap();
        assert_eq!(d.stage, DraftStage::Done);
        assert_eq!(d.added, 1, "the strap rule had no level");
        assert!(d.status.contains("failed on 1 sentence"));
        let t = &st.part_rules()[0];
        assert_eq!(t.source.as_deref(), Some("chip.pdf"));
        assert_eq!((t.rules[0].page, t.rules[0].confirmed), (9, false));
        assert!(t.rules[0].quote.starts_with("Each VDD pin should have"));
        // The same draft again adds nothing.
        let rules = t.rules.clone();
        assert_eq!(st.merge_rules(&t.reference_or_value.clone(), None, rules), 0);
    }

    #[test]
    fn a_pinout_table_names_the_parts_pads_and_the_table_keeps_it() {
        let (mut st, _model, sheets, r) = setup();
        // A one-column pinout for the part: its own pin names, else VDD on
        // a rail, GND on ground, IOn otherwise.
        let table: String = {
            let b = &st.history.head().board;
            let rails = pcb_core::placement::rail_nets(b);
            b.footprints[&r]
                .pads
                .iter()
                .map(|p| {
                    let name = match pcb_core::part_rules::pin_name(p) {
                        n if !n.is_empty() => n.to_string(),
                        _ if rails.contains(&p.net_id) => "VDD".into(),
                        _ if b.net_name(p.net_id).is_some_and(pcb_core::model::is_ground_net_name) => "GND".into(),
                        _ => format!("IO{}", p.pad_number),
                    };
                    format!("{} {name} I/O Pin\n", p.pad_number)
                })
                .collect()
        };
        st.read_datasheet(&r, "chip.pdf", b"%PDF");
        let (id, key, _) = sheets.borrow().reads[0].clone();
        let mut p = pages();
        p.insert(1, Page { page: 4, text: format!("Pin Functions\nPIN\nNO. NAME\n{table}") });
        sheets.borrow_mut().replies.push(DatasheetMsg::Pages { request_id: id, key, name: "chip.pdf".into(), pages: p, index: None });
        st.pump_rules(0.0);
        let pins = st.tables.draft.as_ref().unwrap().pins.clone().expect("the part fits the table");
        assert_eq!(pins.from, "the pinout table, p. 4");
        assert_eq!(pins.names.len(), st.history.head().board.footprints[&r].pads.len());
        // Kept with the table when the draft ends, and said so.
        st.finish_draft();
        assert!(st.tables.draft.as_ref().unwrap().status.contains("Pin names for"), "{}", st.tables.draft.as_ref().unwrap().status);
        assert_eq!(st.part_rules()[0].pins.as_ref(), Some(&pins));
    }

    #[test]
    fn a_failed_embedding_ranks_by_keywords_and_a_scan_says_it_has_no_text() {
        let (mut st, model, sheets, r) = setup();
        st.read_datasheet(&r, "chip.pdf", b"%PDF");
        let id = sheets.borrow().reads[0].0;
        sheets.borrow_mut().replies.push(DatasheetMsg::Pages { request_id: id, key: "k".into(), name: "chip.pdf".into(), pages: pages(), index: None });
        st.pump_rules(0.0);
        let ModelRequest::Embed { request_id, .. } = sent_last(&model) else { panic!() };
        reply(&model, ModelResponse::Error { request_id: Some(request_id), message: "offline".into() });
        st.pump_assistant(1.0);
        let d = st.tables.draft.clone().unwrap();
        assert!(d.ranked_by.starts_with("keywords only"), "{}", d.ranked_by);
        assert!(!d.sentences.is_empty());
        st.read_datasheet(&r, "scan.pdf", b"%PDF");
        let id = sheets.borrow().reads[1].0;
        sheets.borrow_mut().replies.push(DatasheetMsg::Error { request_id: id, message: "This PDF has no text layer".into() });
        st.pump_rules(2.0);
        let d = st.tables.draft.clone().unwrap();
        assert_eq!(d.stage, DraftStage::Failed);
        assert!(d.status.contains("no text layer"));
    }

    #[test]
    fn the_sidecar_exports_and_imports_by_merging() {
        let (mut st, _, _, r) = setup();
        let key = st.history.head().board.footprints[&r].value.clone();
        let rule = PartRule {
            kind: pcb_core::part_rules::PartRuleKind::CapsPerRailPin { rail_glob: "VDD".into(), min_count: 1, value: None, max_mm: None },
            quote: "q".into(),
            page: 2,
            confirmed: true,
        };
        st.merge_rules(&key, Some("a.pdf".into()), vec![rule.clone()]);
        let (name, text) = st.sidecar();
        assert!(name.ends_with(".pcblive.json"));
        st.part_rules_mut().clear();
        st.import_sidecar(0.0, &name, text.as_bytes());
        assert_eq!(st.part_rules().len(), 1);
        assert_eq!(st.part_rules()[0].rules, vec![rule]);
        // Importing again adds nothing; a bad file is refused.
        st.import_sidecar(0.0, &name, text.as_bytes());
        assert_eq!(st.part_rules()[0].rules.len(), 1);
        st.import_sidecar(0.0, "x.pcblive.json", b"not json");
        assert_eq!(st.part_rules().len(), 1);
        // Tables are saved with the viewer's state, per board.
        let p = st.persisted();
        assert_eq!(p.part_rules.unwrap()[&st.rules_board()].len(), 1);
    }
}
