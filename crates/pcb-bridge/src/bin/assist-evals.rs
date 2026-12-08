//! The assistant eval suite's native half (SPEC 14.10).
//!
//! ```text
//! assist-evals build [--board PATH] [--as-of DATE] [--dir DIR] [--no-kicad]
//! assist-evals score [--dir DIR]
//! assist-evals placement [--board PATH]
//! ```
//!
//! `build` reads a board, picks DRC markers, unrouted airwires and parts
//! from it, and writes `cases.json`: each case's facts packet, menu,
//! prompts, template answer and expected answer. KiCad's own DRC
//! (`kicad-cli pcb drc`, found on `KICAD_CLI` or in the usual place) marks
//! which bridge DRC markers KiCad reports too. `labels.json`, if present,
//! holds hand-corrected expected answers by case ID.
//!
//! The browser runner (`assist-evals/run.mjs`) then runs every listed
//! model over the cases and writes `results/<model>.json`; `score` scores
//! those and the templates and writes `assistant-evals.json`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use pcb_core::assist::{self, AssistContext, BlockerKind, MAX_ACTIONS};
use pcb_core::assistant::eval::{self, Case, EvalReport, Expect, Feature, KicadCheck, Reply, Suite};
use pcb_core::assistant::{read_decision, Choice};
use pcb_core::placement::decoupling_report;
use pcb_core::{compute_ratsnest, is_power_net_name, DrcKind, LayerId, NetClass};
use pcb_router::RouteConfig;
use serde::Deserialize;

const DEFAULT_BOARD: &str = "../A500-ARClone/A500-ARClone/A500-ARClone.kicad_pcb";
const DEFAULT_DIR: &str = "crates/pcb-viewer/assist-evals";
const PER_DRC_KIND: usize = 8;
const AIRWIRES: usize = 12;
const PARTS: usize = 16;

type Res<T> = Result<T, Box<dyn std::error::Error>>;

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = PathBuf::from(arg(&args, "--dir").unwrap_or_else(|| DEFAULT_DIR.into()));
    let r = match args.first().map(String::as_str) {
        Some("build") => build(
            &arg(&args, "--board").unwrap_or_else(|| DEFAULT_BOARD.into()),
            &arg(&args, "--as-of").unwrap_or_else(|| "2026-12-07".into()),
            &dir,
            !args.iter().any(|a| a == "--no-kicad"),
        ),
        Some("score") => score(&dir),
        Some("placement") => placement(&arg(&args, "--board").unwrap_or_else(|| DEFAULT_BOARD.into())),
        _ => {
            eprintln!("usage: assist-evals build [--board PATH] [--as-of DATE] [--dir DIR] [--no-kicad] | score [--dir DIR]");
            std::process::exit(2);
        }
    };
    if let Err(e) = r {
        eprintln!("assist-evals: {e}");
        std::process::exit(1);
    }
}

/// The 14.11 placement gate on a board: Find worst, every candidate
/// checked again (no placement issues, a lower score, companions along).
fn placement(board_path: &str) -> Res<()> {
    use pcb_core::placement::{self, propose};
    let board = pcb_core::kicad::parse_kicad_pcb_file(Path::new(board_path)).map_err(|e| format!("{board_path}: {e}"))?;
    let cfg = route_config();
    let map = placement::companions(&board, &cfg.decoupling);
    let ix = placement::ScoreIndex::build(&board);
    let t = std::time::Instant::now();
    let worst = propose::find_worst(&board, &map, propose::FIND_WORST);
    let props = propose::propose(&board, &map, &propose::ProposeConfig::default(), &worst);
    eprintln!("score now: wire {:.1} mm, crossings {}; Find worst took {:.2} s", ix.score.wire_mm, ix.score.crossings, t.elapsed().as_secs_f64());
    let mut bad = 0;
    for p in &props {
        eprintln!("{} (share {:.1} mm){}", p.reference, p.share_mm, p.note.as_ref().map(|n| format!(": {n}")).unwrap_or_default());
        for c in &p.candidates {
            let fp = &board.footprints[&c.reference];
            let mut moved = vec![propose::placed(fp, c.pose.position, c.pose.rotation_deg, c.pose.layer)];
            for (r, q) in &c.followers {
                moved.push(propose::placed(&board.footprints[r], q.position, q.rotation_deg, q.layer));
            }
            let group: std::collections::BTreeSet<String> = moved.iter().map(|f| f.reference.clone()).collect();
            let issues: Vec<String> = moved
                .iter()
                .map(|m| (m.reference.clone(), placement::check_placement(&board, m, &group)))
                .filter(|(_, i)| !i.is_empty())
                .map(|(r, i)| format!("{r}: {}", placement::PlacementIssue::describe(&i)))
                .collect();
            let lower = propose::cost(ix.with_moved(&board, &moved)) < propose::cost(ix.score);
            if !issues.is_empty() || !lower {
                bad += 1;
            }
            eprintln!(
                "  {} ({:.2}, {:.2}) {}° {:?}, moved {:.1} mm, {} followers; {}{}{}",
                c.id,
                c.pose.position[0],
                c.pose.position[1],
                c.pose.rotation_deg,
                c.pose.layer,
                c.moved_mm,
                c.followers.len(),
                c.delta_text(),
                if lower { "" } else { "  NOT LOWER" },
                if issues.is_empty() { String::new() } else { format!("  ISSUES {}", issues.join("; ")) }
            );
        }
    }
    if bad > 0 {
        return Err(format!("{bad} candidates fail the gate").into());
    }
    Ok(())
}

/// As the viewer routes the A500: In1.Cu is the ground plane.
fn route_config() -> RouteConfig {
    RouteConfig { excluded_layers: vec![LayerId::In1Cu], net_classes: NetClass::defaults(), ..RouteConfig::default() }
}

fn context(cfg: &RouteConfig) -> AssistContext {
    AssistContext { net_classes: cfg.net_classes.clone(), default_clearance_mm: cfg.clearance_mm, kicad_linked: false }
}

/// Every `n`th of `v`, at most `max`, spread over the whole list.
fn spread<T: Clone>(v: &[T], max: usize) -> Vec<T> {
    if v.len() <= max {
        return v.to_vec();
    }
    (0..max).map(|i| v[i * v.len() / max].clone()).collect()
}

fn slug(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' { c } else { '_' }).collect()
}

fn to_value<T: serde::Serialize>(v: &T) -> serde_json::Value {
    serde_json::to_value(v).unwrap_or(serde_json::Value::Null)
}

fn choices(actions: &[assist::Action]) -> Vec<Choice> {
    actions.iter().map(Choice::from).collect()
}

fn build(board_path: &str, as_of: &str, dir: &Path, kicad: bool) -> Res<()> {
    let board = pcb_core::kicad::parse_kicad_pcb_file(Path::new(board_path)).map_err(|e| format!("{board_path}: {e}"))?;
    let cfg = route_config();
    let ctx = context(&cfg);
    let mut cases: Vec<Case> = Vec::new();

    // DRC markers, a spread of each kind.
    let markers = pcb_router::drc::check_board(&board, &cfg);
    let kicad_spots = if kicad { kicad_drc(board_path).unwrap_or_else(|e| {
        eprintln!("KiCad DRC skipped: {e}");
        Vec::new()
    }) } else { Vec::new() };
    for kind in [DrcKind::Clearance, DrcKind::Edge, DrcKind::Unconnected, DrcKind::Decoupling] {
        let of_kind: Vec<_> = markers.iter().filter(|m| m.kind == kind).cloned().collect();
        for m in spread(&of_kind, PER_DRC_KIND) {
            let f = assist::drc_facts(&board, &ctx, &m);
            let t = assist::explain_drc(&f);
            let expect = eval::expect_drc(&f);
            let id = format!("drc-{kind:?}-{:.2}-{:.2}", m.at[0], m.at[1]).to_lowercase();
            let mut c = Case::new(id, Feature::Drc, "Explain this design rule check marker: what is wrong, and why.".into(), to_value(&f), choices(&f.actions), t, expect);
            if kicad && kind != DrcKind::Decoupling {
                let reported = kicad_spots.iter().any(|p| (p[0] - m.at[0]).hypot(p[1] - m.at[1]) < 0.5);
                c.kicad = Some(if reported { KicadCheck::Reported } else { KicadCheck::NotReported });
            }
            cases.push(c);
        }
    }

    // Unrouted signal airwires, blocked ends first.
    let mut wires = Vec::new();
    for (net, ws) in compute_ratsnest(&board) {
        let name = board.net_name(net).unwrap_or_default();
        if net == 0 || is_power_net_name(name) {
            continue;
        }
        for w in ws {
            let b = pcb_router::blockers::airwire_blockers(&board, &cfg, net, w.from, w.to);
            let blocked = [&b.from, &b.to].iter().any(|e| e.class != BlockerKind::PathBlocked);
            wires.push((blocked, b));
        }
    }
    wires.sort_by_key(|(blocked, _)| !*blocked);
    let blocked: Vec<_> = wires.iter().filter(|(b, _)| *b).map(|(_, w)| w.clone()).collect();
    let open: Vec<_> = wires.iter().filter(|(b, _)| !*b).map(|(_, w)| w.clone()).collect();
    let mut picked = spread(&blocked, AIRWIRES * 2 / 3);
    picked.extend(spread(&open, AIRWIRES - picked.len()));
    for b in picked {
        let id = format!(
            "airwire-{}-{}-{}",
            slug(&b.net),
            slug(b.from.pad.as_deref().unwrap_or("end")),
            slug(b.to.pad.as_deref().unwrap_or("end"))
        );
        let f = assist::airwire_facts(&board, &ctx, b);
        let t = assist::explain_airwire(&f);
        let expect = eval::expect_airwire(&f);
        cases.push(Case::new(id, Feature::Airwire, "Explain why the router could not route this airwire.".into(), to_value(&f), choices(&f.actions), t, expect));
    }

    // Parts: those with decoupling issues first, then a spread of the rest.
    let mut with_issues: Vec<String> = Vec::new();
    for i in decoupling_report(&board, &cfg.decoupling) {
        let r = i.reference().to_string();
        if !with_issues.contains(&r) {
            with_issues.push(r);
        }
    }
    let others: Vec<String> = board.footprints.keys().filter(|r| !with_issues.contains(r)).cloned().collect();
    let mut parts = spread(&with_issues, PARTS / 2);
    parts.extend(spread(&others, PARTS - parts.len()));
    for r in parts {
        let Some(f) = assist::part_facts(&board, &ctx, &cfg.decoupling, &cfg.part_rules, &r, &[]) else { continue };
        let t = assist::explain_part(&f);
        let expect = eval::expect_part(&f);
        let what = format!("Review part {r}: what needs attention, most important first.");
        cases.push(Case::new(format!("part-{}", slug(&r)), Feature::Part, what, to_value(&f), choices(&f.actions), t, expect));
    }

    // Hand corrections.
    let labels_path = dir.join("labels.json");
    if labels_path.exists() {
        let labels: BTreeMap<String, Expect> = serde_json::from_str(&std::fs::read_to_string(&labels_path)?)?;
        for c in &mut cases {
            if let Some(e) = labels.get(&c.id) {
                c.expect = Expect { by: "hand".into(), ..e.clone() };
            }
        }
    }

    // Ask the board's questions, hand-written; every name must be on the
    // board (or be a DRC kind, or text for `find`).
    let mut questions = Vec::new();
    let questions_path = dir.join("questions.json");
    if questions_path.exists() {
        let list: Vec<eval::Question> = serde_json::from_str(&std::fs::read_to_string(&questions_path)?)?;
        for q in list {
            for n in &q.names {
                let known = assist::query::resolve_part(&board, n).is_ok()
                    || assist::query::resolve_net(&board, n).is_ok()
                    || assist::query::resolve_layer(n).is_ok()
                    || ["clearance", "edge", "unconnected", "decoupling"].contains(&n.as_str())
                    || q.queries.iter().any(|t| t == "find");
                if !known {
                    return Err(format!("questions.json: {}: {n} is not on the board", q.id).into());
                }
            }
            questions.push(eval::QuestionCase::new(q));
        }
    }

    let drafts = draft_cases(&board, dir)?;
    let places = place_cases(&board, dir)?;

    let models = pcb_core::assistant::MODELS.iter().map(|m| m.id.to_string()).collect();
    let small_models = pcb_core::assistant::MODELS.iter().filter(|m| m.small).map(|m| m.id.to_string()).collect();
    let suite = Suite { board: board_path.replace('\\', "/"), board_as_of: as_of.into(), models, cases, questions, small_models, drafts, places };
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join("cases.json"), serde_json::to_string_pretty(&suite)?)?;
    let count = |f: Feature| suite.cases.iter().filter(|c| c.feature == f).count();
    eprintln!(
        "{} cases: {} DRC ({} also reported by KiCad), {} airwires, {} parts; {} questions; {} datasheets; {} placement goals",
        suite.cases.len(),
        count(Feature::Drc),
        suite.cases.iter().filter(|c| c.kicad == Some(KicadCheck::Reported)).count(),
        count(Feature::Airwire),
        count(Feature::Part),
        suite.questions.len(),
        suite.drafts.len(),
        suite.places.len()
    );
    Ok(())
}

/// Drafting cases (14.8a): each hand-checked datasheet in `drafting.json`
/// whose text `run.mjs --extract` has saved (`datasheets/<file>.pages.json`,
/// from pdf.js as the viewer reads it). Sections are ranked by keywords
/// only: the viewer's ranking by meaning needs the browser.
fn draft_cases(board: &pcb_core::BoardSnapshot, dir: &Path) -> Res<Vec<eval::DraftCase>> {
    use pcb_core::assist::datasheet::{self, Page};
    use pcb_core::assistant::draft;
    let path = dir.join("drafting.json");
    if !path.exists() {
        return Ok(Vec::new());
    }
    let specs: Vec<eval::DraftSpec> = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
    let mut out = Vec::new();
    for spec in specs {
        let pages_path = dir.join("datasheets").join(format!("{}.pages.json", spec.file));
        if !pages_path.exists() {
            eprintln!("{}: no {} (run run.mjs --extract first); skipped", spec.id, pages_path.display());
            continue;
        }
        let fp = board.footprints.get(&spec.reference).ok_or_else(|| format!("drafting.json: {}: {} is not on the board", spec.id, spec.reference))?;
        let pages: Vec<Page> = serde_json::from_str(&std::fs::read_to_string(&pages_path)?)?;
        let sections = datasheet::split_sections(&pages);
        let mut ranked = datasheet::rank_by_keywords(&sections);
        ranked.truncate(datasheet::EMBED_CANDIDATES);
        let sentences = datasheet::draft_sentences(&sections, &ranked);
        let sources_shown: Vec<bool> = spec
            .expect
            .iter()
            .map(|e| sentences.iter().any(|s| s.page == e.page && s.text.to_uppercase().contains(&e.rail.to_uppercase())))
            .collect();
        let value = if fp.value.trim().is_empty() { spec.reference.clone() } else { fp.value.trim().to_string() };
        let supply = draft::supply_pins(board, fp);
        let nets = draft::supply_nets(board, fp);
        let calls = sentences.iter().map(|s| draft::sentence_messages(&format!("{value} ({})", spec.reference), &supply, &nets, s)).collect();
        let schema = draft::sentence_schema();
        eprintln!(
            "{}: {} pages, {} sections, {} sentences; expected sources shown {}/{}",
            spec.id,
            pages.len(),
            sections.len(),
            sentences.len(),
            sources_shown.iter().filter(|x| **x).count(),
            sources_shown.len()
        );
        let names = draft::part_names(board, fp);
        let rails = draft::supply_names(board, fp);
        out.push(eval::DraftCase { spec, sentences, sources_shown, names, supply: rails, calls, schema });
    }
    Ok(out)
}

/// `placement.json`'s goals: each part's candidates as the viewer finds
/// them, the ones that meet the goal best, and the prompt.
fn place_cases(board: &pcb_core::BoardSnapshot, dir: &Path) -> Res<Vec<eval::PlaceCase>> {
    use pcb_core::assistant::place;
    use pcb_core::placement::propose;
    let path = dir.join("placement.json");
    if !path.exists() {
        return Ok(Vec::new());
    }
    let specs: Vec<eval::PlaceSpec> = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
    let cfg = route_config();
    let mut out = Vec::new();
    for spec in specs {
        if !board.footprints.contains_key(&spec.part) {
            return Err(format!("placement.json: {}: {} is not on the board", spec.id, spec.part).into());
        }
        let req = propose::ProposeRequest { refs: Some(vec![spec.part.clone()]), decoupling: cfg.decoupling, with_companions: true, config: Default::default() };
        let Some(proposal) = propose::run(board, &req).into_iter().next() else { continue };
        let best = place::best_for_goal(board, &proposal, &spec.prefers);
        if best.is_empty() || best.len() == proposal.candidates.len() {
            eprintln!("{}: no candidate tells the goal apart ({} of {} meet it); skipped", spec.id, best.len(), proposal.candidates.len());
            continue;
        }
        let messages = place::goal_messages(&spec.goal, std::slice::from_ref(&spec.part));
        let schema = place::goal_schema();
        out.push(eval::PlaceCase { spec, proposal, best, messages, schema });
    }
    Ok(out)
}

/// Where KiCad's DRC finds problems, in mm.
fn kicad_drc(board_path: &str) -> Res<Vec<[f64; 2]>> {
    let cli = std::env::var("KICAD_CLI").unwrap_or_else(|_| {
        ["C:/Program Files/KiCad/10.0/bin/kicad-cli.exe", "/usr/bin/kicad-cli", "/Applications/KiCad/KiCad.app/Contents/MacOS/kicad-cli"]
            .into_iter()
            .find(|p| Path::new(p).exists())
            .unwrap_or("kicad-cli")
            .to_string()
    });
    let out = std::env::temp_dir().join("pcb-live-assist-evals-drc.json");
    let status = std::process::Command::new(&cli)
        .args(["pcb", "drc", "--format", "json", "--severity-all", "--units", "mm", "-o"])
        .arg(&out)
        .arg(board_path)
        .status()
        .map_err(|e| format!("cannot run {cli}: {e}"))?;
    if !status.success() && !out.exists() {
        return Err(format!("{cli} failed: {status}").into());
    }
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&out)?)?;
    let mut spots = Vec::new();
    for list in ["violations", "unconnected_items"] {
        for viol in v[list].as_array().into_iter().flatten() {
            for item in viol["items"].as_array().into_iter().flatten() {
                if let (Some(x), Some(y)) = (item["pos"]["x"].as_f64(), item["pos"]["y"].as_f64()) {
                    spots.push([x, y]);
                }
            }
        }
    }
    eprintln!("KiCad DRC: {} item positions", spots.len());
    Ok(spots)
}

/// A model's run, as `run.mjs` writes it.
#[derive(Deserialize)]
struct RunFile {
    model: String,
    #[serde(default)]
    load_ms: Option<f64>,
    replies: Vec<RawReply>,
}

#[derive(Deserialize)]
struct RawReply {
    id: String,
    #[serde(default)]
    decision: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    decide_ms: f64,
    #[serde(default)]
    write_ms: f64,
    #[serde(default)]
    tokens: usize,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    decide_mode: Option<String>,
}

fn score(dir: &Path) -> Res<()> {
    let suite: Suite = serde_json::from_str(&std::fs::read_to_string(dir.join("cases.json"))?)?;
    let board = pcb_core::kicad::parse_kicad_pcb_file(Path::new(&suite.board)).map_err(|e| format!("{}: {e}", suite.board))?;
    let by_id: BTreeMap<&str, &Case> = suite.cases.iter().map(|c| (c.id.as_str(), c)).collect();
    let mut report = EvalReport {
        board: suite.board.clone(),
        board_as_of: suite.board_as_of.clone(),
        cases: suite.cases.len(),
        templates: eval::score_suite(&board, &suite, "templates", &eval::template_replies(&suite)),
        models: Vec::new(),
    };
    // The queries run on the board as built, with the bridge's DRC.
    let cfg = route_config();
    let ctx = context(&cfg);
    let ratsnest = compute_ratsnest(&board);
    let drc = pcb_router::drc::check_board(&board, &cfg);
    let input = assist::query::QueryInput { board: &board, ctx: &ctx, ratsnest: &ratsnest, drc: &drc, decoupling: &cfg.decoupling, part_rules: &cfg.part_rules, blockers: None };
    let results = dir.join("results");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&results)
        .map(|d| d.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.extension().is_some_and(|x| x == "json")).collect())
        .unwrap_or_default();
    files.sort();
    for p in files {
        let run: RunFile = serde_json::from_str(&std::fs::read_to_string(&p)?).map_err(|e| format!("{}: {e}", p.display()))?;
        let questions: BTreeMap<String, Result<String, String>> = run
            .replies
            .iter()
            .filter(|r| suite.questions.iter().any(|q| q.question.id == r.id))
            .map(|r| (r.id.clone(), r.error.clone().map_or_else(|| Ok(r.decision.clone()), Err)))
            .collect();
        let drafts: BTreeMap<String, Result<String, String>> = run
            .replies
            .iter()
            .filter(|r| suite.drafts.iter().any(|d| r.id.starts_with(&format!("{}#", d.spec.id))))
            .map(|r| (r.id.clone(), r.error.clone().map_or_else(|| Ok(r.decision.clone()), Err)))
            .collect();
        let places: BTreeMap<String, Result<String, String>> = run
            .replies
            .iter()
            .filter(|r| suite.places.iter().any(|p| p.spec.id == r.id))
            .map(|r| (r.id.clone(), r.error.clone().map_or_else(|| Ok(r.decision.clone()), Err)))
            .collect();
        let replies: BTreeMap<String, Reply> = run
            .replies
            .into_iter()
            .filter_map(|r| {
                let c = by_id.get(r.id.as_str())?;
                // The model's own pick, as the viewer checks it; an
                // unreadable decision scores no buttons.
                let picked = read_decision(&r.decision, &c.choices, MAX_ACTIONS).unwrap_or_default();
                Some((r.id.clone(), Reply { id: r.id, picked, text: r.text, decide_ms: r.decide_ms, write_ms: r.write_ms, tokens: r.tokens, error: r.error, decide_mode: r.decide_mode }))
            })
            .collect();
        let mut s = eval::score_suite(&board, &suite, &run.model, &replies);
        s.load_ms = run.load_ms;
        if !questions.is_empty() {
            let calls = if suite.small_models.contains(&run.model) { 1 } else { assist::query::CALLS_MAX };
            s.questions = Some(eval::score_questions(&input, &suite.questions, &questions, calls));
        }
        if !drafts.is_empty() {
            s.drafts = Some(eval::score_drafts(&suite.drafts, &drafts));
            confirmed_misses(&board, &cfg, &suite.drafts, &drafts, &run.model);
        }
        if !places.is_empty() {
            s.places = Some(eval::score_places(&board, &suite.places, &places));
            for c in &suite.places {
                if let Some(Ok(t)) = places.get(&c.spec.id) {
                    eprintln!("{} {} (best {}): {}", run.model, c.spec.id, c.best.join("/"), t.replace('\n', " "));
                }
            }
        }
        report.models.push(s);
    }
    std::fs::write(dir.join("assistant-evals.json"), serde_json::to_string_pretty(&report)?)?;
    print_report(&report);
    Ok(())
}

/// The 14.11 check: each case's drafted rules, all confirmed, against its
/// part on the board; the misses the DRC would report.
fn confirmed_misses(
    board: &pcb_core::BoardSnapshot,
    cfg: &RouteConfig,
    cases: &[eval::DraftCase],
    replies: &BTreeMap<String, Result<String, String>>,
    model: &str,
) {
    for c in cases {
        let Some(mut rules) = c.drafted(replies) else { continue };
        for r in &mut rules {
            r.confirmed = true;
        }
        let table = pcb_core::part_rules::PartRules { reference_or_value: c.spec.reference.clone(), rules, source: Some(c.spec.file.clone()), pins: None };
        let misses = pcb_router::drc::part_rule_markers(board, &[table], &cfg.decoupling);
        eprintln!("{model} {}: {} PartRule misses once confirmed", c.spec.id, misses.len());
        for m in misses.iter().take(8) {
            eprintln!("    {}", m.detail.as_deref().unwrap_or("?"));
        }
    }
}

fn print_report(r: &EvalReport) {
    eprintln!("{} cases from {} ({})", r.cases, r.board, r.board_as_of);
    for m in std::iter::once(&r.templates).chain(&r.models) {
        eprintln!("{}:", m.model);
        for (k, f) in &m.features {
            eprintln!(
                "  {k:<10} n={:<3} action {:.2}  names {:.2}  invented {:.2}/answer  failed {}",
                f.cases, f.action, f.names, f.invented, f.failed
            );
        }
        if let Some(q) = &m.questions {
            eprintln!(
                "  questions  n={:<3} valid {:.2}  intent {:.2} (n={})  coverage {:.2}  failed {}  ({} call(s) a question)",
                q.cases, q.valid, q.intent, q.single, q.coverage, q.failed, q.calls_max
            );
        }
        if let Some(d) = &m.drafts {
            eprintln!(
                "  drafts     n={:<3} recall {:.2} ({}/{} expected rules; {} not shown by the ranking)  {} rules drafted, {} others  failed {}",
                d.cases, d.recall, d.found, d.expected, d.not_shown, d.rules, d.others, d.failed
            );
        }
        if let Some(p) = &m.places {
            eprintln!(
                "  places     n={:<3} goal read {:.2}; goal met first {:.2} ({}/{}); by score alone {:.2}  unreadable {}  failed {}",
                p.cases, p.intent, p.hit_rate, p.hits, p.cases, p.baseline_rate, p.unreadable, p.failed
            );
        }
        if m.code_picked > 0 {
            eprintln!("  buttons picked by code in {} cases, as in the viewer", m.code_picked);
        }
        if m.unconstrained > 0 {
            eprintln!("  {} decisions made without the schema (the engine's grammar failed)", m.unconstrained);
        }
        if let (Some(ms), Some(tps)) = (m.answer_ms, m.tokens_per_s) {
            eprintln!("  {:.1} s per answer, {tps:.1} tokens/s", ms / 1000.0);
        }
    }
}
