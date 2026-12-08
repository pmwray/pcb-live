//! The Inspector's **Part rules** table and the Assistant tab's part
//! tables (SPEC 14.8a).

use egui::{Color32, RichText, Ui};
use pcb_core::part_rules::{PartRule, PartRuleKind, PartRules, StrapLevel};

use crate::rules::{DraftStage, PickKind};
use crate::state::ViewerState;

const MISS: Color32 = Color32::from_rgb(90, 200, 250);

/// A row being edited: its table and index, and the edited copy.
#[derive(Clone, Debug, PartialEq)]
pub struct RuleEdit {
    pub table: usize,
    pub rule: usize,
    pub draft: PartRule,
}

fn kind_name(k: &PartRuleKind) -> &'static str {
    match k {
        PartRuleKind::CapsPerRailPin { .. } => "Caps per rail pin",
        PartRuleKind::BulkCap { .. } => "Bulk cap",
        PartRuleKind::StrapPin { .. } => "Strap pin",
        PartRuleKind::RailVoltage { .. } => "Rail voltage",
    }
}

/// The same rail under another kind, for the kind picker.
fn with_kind(k: &PartRuleKind, to: usize) -> PartRuleKind {
    let rail = match k {
        PartRuleKind::CapsPerRailPin { rail_glob, .. } | PartRuleKind::BulkCap { rail_glob, .. } | PartRuleKind::RailVoltage { rail_glob, .. } => {
            rail_glob.clone()
        }
        PartRuleKind::StrapPin { pad, .. } => pad.clone(),
    };
    match to {
        0 => PartRuleKind::CapsPerRailPin { rail_glob: rail, min_count: 1, value: Some("100n".into()), max_mm: None },
        1 => PartRuleKind::BulkCap { rail_glob: rail, min_uf: 10.0, max_mm: None },
        2 => PartRuleKind::StrapPin { pad: rail, level: StrapLevel::High, via: None },
        _ => PartRuleKind::RailVoltage { rail_glob: rail, min_v: 3.0, max_v: 3.6 },
    }
}

fn kind_index(k: &PartRuleKind) -> usize {
    match k {
        PartRuleKind::CapsPerRailPin { .. } => 0,
        PartRuleKind::BulkCap { .. } => 1,
        PartRuleKind::StrapPin { .. } => 2,
        PartRuleKind::RailVoltage { .. } => 3,
    }
}

fn opt_text(ui: &mut Ui, v: &mut Option<String>, hint: &str) {
    let mut t = v.clone().unwrap_or_default();
    ui.add(egui::TextEdit::singleline(&mut t).hint_text(hint).desired_width(90.0));
    *v = Some(t.trim().to_string()).filter(|t| !t.is_empty());
}

fn opt_mm(ui: &mut Ui, v: &mut Option<f64>, default: f64) {
    let mut on = v.is_some();
    ui.horizontal(|ui| {
        ui.checkbox(&mut on, "").on_hover_text(format!("Off: the decoupling distance, {default} mm"));
        if on {
            let mut x = v.unwrap_or(default);
            ui.add(egui::DragValue::new(&mut x).range(0.1..=100.0).speed(0.1).suffix(" mm"));
            *v = Some(x);
        } else {
            *v = None;
            ui.label(RichText::new(format!("{default} mm")).weak());
        }
    });
}

/// Edit a rule's fields; `true` when Done is clicked.
fn edit_rule(ui: &mut Ui, r: &mut PartRule, default_mm: f64) -> Option<bool> {
    let mut out = None;
    egui::Frame::group(ui.style()).show(ui, |ui| {
        egui::Grid::new("rule-edit").num_columns(2).spacing([6.0, 3.0]).show(ui, |ui| {
            ui.label("Kind");
            let mut k = kind_index(&r.kind);
            egui::ComboBox::from_id_salt("rule-kind").selected_text(kind_name(&r.kind)).show_ui(ui, |ui| {
                for (i, n) in ["Caps per rail pin", "Bulk cap", "Strap pin", "Rail voltage"].iter().enumerate() {
                    ui.selectable_value(&mut k, i, *n);
                }
            });
            if k != kind_index(&r.kind) {
                r.kind = with_kind(&r.kind, k);
            }
            ui.end_row();
            match &mut r.kind {
                PartRuleKind::CapsPerRailPin { rail_glob, min_count, value, max_mm } => {
                    ui.label("Rail").on_hover_text("A pin name or net name; * and ? match any text");
                    ui.text_edit_singleline(rail_glob);
                    ui.end_row();
                    ui.label("Caps per pin");
                    ui.add(egui::DragValue::new(min_count).range(1..=4));
                    ui.end_row();
                    ui.label("Value").on_hover_text("Empty: any cap. Alternatives: 10n/22n");
                    opt_text(ui, value, "any");
                    ui.end_row();
                    ui.label("Within");
                    opt_mm(ui, max_mm, default_mm);
                    ui.end_row();
                }
                PartRuleKind::BulkCap { rail_glob, min_uf, max_mm } => {
                    ui.label("Rail");
                    ui.text_edit_singleline(rail_glob);
                    ui.end_row();
                    ui.label("At least");
                    ui.add(egui::DragValue::new(min_uf).range(0.01..=10000.0).speed(0.1).suffix(" µF"));
                    ui.end_row();
                    ui.label("Within");
                    opt_mm(ui, max_mm, 10.0);
                    ui.end_row();
                }
                PartRuleKind::StrapPin { pad, level, via } => {
                    ui.label("Pin").on_hover_text("A pad number or pin name");
                    ui.text_edit_singleline(pad);
                    ui.end_row();
                    ui.label("Level");
                    ui.horizontal(|ui| {
                        for l in [StrapLevel::High, StrapLevel::Low, StrapLevel::Float] {
                            ui.selectable_value(level, l, l.word());
                        }
                    });
                    ui.end_row();
                    ui.label("Through").on_hover_text("The pull resistor's value, if the datasheet names one");
                    opt_text(ui, via, "10k");
                    ui.end_row();
                }
                PartRuleKind::RailVoltage { rail_glob, min_v, max_v } => {
                    ui.label("Rail");
                    ui.text_edit_singleline(rail_glob);
                    ui.end_row();
                    ui.label("Range");
                    ui.horizontal(|ui| {
                        ui.add(egui::DragValue::new(min_v).range(0.0..=100.0).speed(0.05).suffix(" V"));
                        ui.label("to");
                        ui.add(egui::DragValue::new(max_v).range(0.0..=100.0).speed(0.05).suffix(" V"));
                    });
                    ui.end_row();
                }
            }
            ui.label("Page");
            ui.add(egui::DragValue::new(&mut r.page).range(0..=9999));
            ui.end_row();
            ui.label("Quote");
            ui.add(egui::TextEdit::multiline(&mut r.quote).desired_rows(2).desired_width(f32::INFINITY));
            ui.end_row();
        });
        ui.horizontal(|ui| {
            if ui.button("Done").clicked() {
                out = Some(true);
            }
            if ui.button("Cancel").clicked() {
                out = Some(false);
            }
        });
    });
    out
}

/// What the table section asks for after drawing.
enum Change {
    Confirm(usize, usize, bool),
    Delete(usize, usize),
    DeleteTable(usize),
    Edit(usize, usize),
    Add,
}

/// The Inspector's Part rules for the selected part.
pub fn part_rules_section(ui: &mut Ui, st: &mut ViewerState, time: f64) {
    let Some(r) = st.selection.footprint.clone() else { return };
    let board = st.history.head().board.clone();
    let Some(fp) = board.footprints.get(&r) else { return };
    if fp.pads.len() < 3 {
        return;
    }
    let tables: Vec<(usize, PartRules)> = st.part_rules().iter().cloned().enumerate().filter(|(_, t)| t.applies_to(fp)).collect();
    let misses = pcb_core::part_rules::check_part_rules(&board, st.part_rules(), &st.router.decoupling());
    let drafting = st.tables.draft.as_ref().is_some_and(|d| d.reference == r);
    let n: usize = tables.iter().map(|(_, t)| t.rules.len()).sum();
    let title = if n > 0 { format!("Part rules ({n})") } else { "Part rules".to_string() };
    let mut change: Option<Change> = None;
    let default_mm = st.router.decap_max_mm;
    egui::CollapsingHeader::new(title).id_salt("part-rules").default_open(n > 0 || drafting).show(ui, |ui| {
        if tables.is_empty() {
            ui.label(RichText::new("No rules for this part yet. Add a datasheet to draft them, or add one by hand.").small().weak());
        }
        for (ti, t) in &tables {
            ui.horizontal(|ui| {
                ui.label(RichText::new(&t.reference_or_value).strong());
                if let Some(s) = &t.source {
                    ui.label(RichText::new(format!("from {s}")).small().weak());
                }
                if ui.small_button("×").on_hover_text("Delete this table").clicked() {
                    change = Some(Change::DeleteTable(*ti));
                }
            });
            if let Some(p) = &t.pins {
                ui.label(RichText::new(format!("Pin names for {} pads from {}", p.names.len(), p.from)).small().weak())
                    .on_hover_text("Pads the board gives no pin name are named from the datasheet's pinout table, for drafting and for the check.");
            }
            for (ri, rule) in t.rules.iter().enumerate() {
                if st.tables.editing.as_ref().is_some_and(|e| e.table == *ti && e.rule == ri) {
                    let mut e = st.tables.editing.clone().expect("editing");
                    match edit_rule(ui, &mut e.draft, default_mm) {
                        Some(true) => {
                            if let Some(slot) = st.part_rules_mut().get_mut(*ti).and_then(|t| t.rules.get_mut(ri)) {
                                *slot = e.draft.clone();
                            }
                            st.tables.editing = None;
                            st.rules_changed(time);
                        }
                        Some(false) => st.tables.editing = None,
                        None => st.tables.editing = Some(e),
                    }
                    continue;
                }
                ui.horizontal(|ui| {
                    let mut c = rule.confirmed;
                    if ui.checkbox(&mut c, "").on_hover_text("Confirmed rules are checked; drafted rows start unconfirmed").changed() {
                        change = Some(Change::Confirm(*ti, ri, c));
                    }
                    let text = RichText::new(rule.kind.describe());
                    let text = if rule.confirmed { text } else { text.italics() };
                    let label = ui.label(text);
                    if !rule.quote.is_empty() {
                        label.on_hover_text(format!("“{}”", rule.quote));
                    }
                    if rule.page > 0 {
                        ui.label(RichText::new(format!("p. {}", rule.page)).small().weak());
                    }
                    if ui.small_button("✎").on_hover_text("Edit").clicked() {
                        change = Some(Change::Edit(*ti, ri));
                    }
                    if ui.small_button("🗑").on_hover_text("Delete this row").clicked() {
                        change = Some(Change::Delete(*ti, ri));
                    }
                });
                if !rule.quote.is_empty() {
                    let q: String = rule.quote.chars().take(160).collect();
                    let more = if rule.quote.chars().count() > 160 { "…" } else { "" };
                    ui.label(RichText::new(format!("“{q}{more}”")).small().weak().italics());
                }
                for m in misses.iter().filter(|m| m.reference == r && m.table == t.reference_or_value && m.rule == ri) {
                    ui.label(RichText::new(&m.text).small().color(MISS));
                }
            }
        }
        ui.horizontal(|ui| {
            if ui.button("Add rule").on_hover_text("A row by hand, for this part's value").clicked() {
                change = Some(Change::Add);
            }
            let web = cfg!(target_arch = "wasm32");
            let busy = st.tables.picking.is_some() || st.tables.draft.as_ref().is_some_and(|d| d.working());
            let add = ui.add_enabled(web && !busy, egui::Button::new("Add datasheet…"));
            let add = if web {
                add.on_hover_text("Pick the part's PDF datasheet, or drop it on the window; the assistant drafts rules from it")
            } else {
                add.on_disabled_hover_text("Reading datasheets needs the web viewer")
            };
            if add.clicked() {
                st.pick(PickKind::Datasheet(r.clone()));
            }
        });
        if drafting {
            draft_status(ui, st);
        }
    });
    if let Some(c) = change {
        apply(st, c, &r, time);
    }
}

fn apply(st: &mut ViewerState, c: Change, reference: &str, time: f64) {
    match c {
        Change::Confirm(t, r, on) => {
            if let Some(rule) = st.part_rules_mut().get_mut(t).and_then(|t| t.rules.get_mut(r)) {
                rule.confirmed = on;
            }
        }
        Change::Delete(t, r) => {
            if let Some(tab) = st.part_rules_mut().get_mut(t) {
                if r < tab.rules.len() {
                    tab.rules.remove(r);
                }
            }
            st.tables.editing = None;
        }
        Change::DeleteTable(t) => {
            if t < st.part_rules().len() {
                st.part_rules_mut().remove(t);
            }
            st.tables.editing = None;
        }
        Change::Edit(t, r) => {
            if let Some(rule) = st.part_rules().get(t).and_then(|t| t.rules.get(r)).cloned() {
                st.tables.editing = Some(RuleEdit { table: t, rule: r, draft: rule });
            }
            return;
        }
        Change::Add => {
            let board = &st.history.head().board;
            let Some(fp) = board.footprints.get(reference) else { return };
            let key = if fp.value.trim().is_empty() { reference.to_string() } else { fp.value.trim().to_string() };
            let kept = st.part_rules().iter().filter(|t| t.applies_to(fp)).find_map(|t| t.pins.as_ref());
            let fp = pcb_core::part_rules::with_pin_names(fp, kept);
            let rail = pcb_core::assistant::draft::supply_pins(board, &fp).first().map_or("VDD".to_string(), |(n, _)| n.clone());
            let rule = PartRule {
                kind: PartRuleKind::CapsPerRailPin { rail_glob: rail, min_count: 1, value: Some("100n".into()), max_mm: None },
                quote: String::new(),
                page: 0,
                confirmed: false,
            };
            let tables = st.part_rules_mut();
            let ti = match tables.iter().position(|t| t.reference_or_value.eq_ignore_ascii_case(&key)) {
                Some(i) => i,
                None => {
                    tables.push(PartRules { reference_or_value: key, rules: Vec::new(), source: None, pins: None });
                    tables.len() - 1
                }
            };
            tables[ti].rules.push(rule.clone());
            let ri = tables[ti].rules.len() - 1;
            st.tables.editing = Some(RuleEdit { table: ti, rule: ri, draft: rule });
            return;
        }
    }
    st.rules_changed(time);
}

/// The draft in progress, or how it ended.
fn draft_status(ui: &mut Ui, st: &mut ViewerState) {
    let Some(d) = st.tables.draft.clone() else { return };
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            if d.working() && d.stage != DraftStage::WaitingForModel {
                ui.spinner();
            }
            ui.label(RichText::new(&d.file).strong());
            ui.label(&d.status);
        });
        if !d.ranked_by.is_empty() {
            let by = if d.by.is_empty() { String::new() } else { format!("; drafted by {}", d.by) };
            ui.label(RichText::new(format!("Sections ranked by {}{by}.", d.ranked_by)).small().weak());
        }
        if !d.sentences.is_empty() {
            egui::CollapsingHeader::new(format!("{} sentences sent to the model", d.sentences.len())).id_salt("draft-sentences").show(ui, |ui| {
                for s in &d.sentences {
                    ui.label(RichText::new(format!("[{}] p. {}: {}", s.n, s.page, s.text)).small());
                }
            });
        }
        if d.stage == DraftStage::WaitingForModel && st.assistant.asking {
            ui.label(format!(
                "Drafting needs an assistant model: {}. It downloads once and runs in this browser.",
                st.assistant.info().describe()
            ));
            ui.horizontal(|ui| {
                if ui.button("Download").clicked() {
                    st.assistant.load();
                }
                if ui.button("Not now").clicked() {
                    st.assistant.not_now();
                    st.drop_pending_draft();
                }
            });
        }
        if let crate::assistant::ModelState::Loading { progress, .. } = &st.assistant.state {
            if d.stage == DraftStage::WaitingForModel {
                ui.add(egui::ProgressBar::new(*progress as f32).show_percentage().text(format!("Loading {}", st.assistant.info().name)));
            }
        }
        let label = if d.working() { "Cancel" } else { "Close" };
        if ui.small_button(label).clicked() {
            st.cancel_draft();
        }
    });
}

/// The Assistant tab's part tables: what this board has, export and import.
pub fn tables_section(ui: &mut Ui, st: &mut ViewerState) {
    let tables = st.part_rules().to_vec();
    let n: usize = tables.iter().map(|t| t.rules.len()).sum();
    egui::CollapsingHeader::new(format!("Part tables ({n} rules)")).id_salt("part-tables").default_open(false).show(ui, |ui| {
        if tables.is_empty() {
            ui.label(
                RichText::new("Select a part and use Part rules in the Inspector to draft rules from its datasheet, or import a sidecar file.")
                    .small()
                    .weak(),
            );
        }
        for t in &tables {
            let c = t.rules.iter().filter(|r| r.confirmed).count();
            ui.label(format!("{}: {} rules, {c} confirmed", t.reference_or_value, t.rules.len()));
        }
        let (name, _) = st.sidecar();
        ui.horizontal(|ui| {
            if ui.add_enabled(!tables.is_empty() && st.tables.saving.is_none(), egui::Button::new("Export…")).on_hover_text(format!("Save {name}")).clicked() {
                st.export_sidecar();
            }
            if ui.add_enabled(st.tables.picking.is_none(), egui::Button::new("Import…")).on_hover_text("Add the rules of a .pcblive.json file (or drop it on the window)").clicked() {
                st.pick(PickKind::Sidecar);
            }
        });
        ui.label(RichText::new("Tables are kept in this browser per board; the DRC checks confirmed rows.").small().weak());
    });
}
