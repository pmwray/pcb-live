//! Drafting part tables from datasheet text (SPEC 14.8a).
//!
//! Code picks the sentences (ranked sections, cut into sentences that may
//! state a rule) and the model reads them one at a time, turning each into
//! at most two rules, or none. Code takes each row's quote and page from
//! its sentence, so a drafted row's quote is always the datasheet's own
//! sentence on its own page. Every drafted row starts unconfirmed.
//!
//! One short request per sentence, as intent-first does for Ask the
//! board: the default model reads one sentence far better than a page of
//! them, and a small GPU has reset on long prompts back to back.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use super::ChatMessage;
use crate::assist::datasheet::Sentence;
use crate::model::{BoardSnapshot, Footprint};
use crate::part_rules::{pin_name, PartRule, PartRuleKind, StrapLevel};
use crate::placement::{is_power_pin_function, rail_nets};

/// At most this many rules from one sentence.
pub const SENTENCE_RULES_MAX: usize = 2;

const KINDS: [&str; 4] = ["caps_per_pin", "bulk_cap", "strap_pin", "rail_voltage"];

/// A sentence's JSON schema: `{"rules": [...]}`, at most two.
pub fn sentence_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "rules": {
                "type": "array",
                "maxItems": SENTENCE_RULES_MAX,
                "items": {
                    "type": "object",
                    "properties": {
                        "kind": { "type": "string", "enum": KINDS },
                        "rail": { "type": "string" },
                        "count": { "type": "integer", "minimum": 1, "maximum": 4 },
                        "value": { "type": "string" },
                        "min_uf": { "type": "number" },
                        "max_mm": { "type": "number" },
                        "pin": { "type": "string" },
                        "level": { "type": "string", "enum": ["high", "low", "float"] },
                        "via": { "type": "string" },
                        "min_v": { "type": "number" },
                        "max_v": { "type": "number" },
                    },
                    "required": ["kind"],
                },
            },
        },
        "required": ["rules"],
    })
}

/// The part's supply pins by pin name, with their pad numbers:
/// `[("DVDD", ["10", "32", "51"]), ...]`. Pins with a supply pin name
/// only: a signal pin on a net with a cap to ground (a filtered input,
/// NRST) is not one, though that net may count as a rail.
pub fn supply_pins(board: &BoardSnapshot, fp: &Footprint) -> Vec<(String, Vec<String>)> {
    let mut by: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for p in &fp.pads {
        let name = pin_name(p);
        let ground = board.net_name(p.net_id).is_some_and(crate::model::is_ground_net_name);
        if name.is_empty() || ground || name.to_ascii_uppercase().contains("GND") {
            continue;
        }
        if is_power_pin_function(name) {
            by.entry(name.to_string()).or_default().push(p.pad_number.clone());
        }
    }
    by.into_iter().collect()
}

/// The part's supply nets, by leaf name (after the last `/`): the rails
/// its pads are on that have a power name (`+3V3`, `VDD_CORE`) or meet a
/// supply pin of the part, ground left out. A signal net with a cap to
/// ground counts as a rail but is not one of these.
pub fn supply_nets(board: &BoardSnapshot, fp: &Footprint) -> Vec<String> {
    let rails = rail_nets(board);
    let supply_pin_nets: Vec<_> = fp.pads.iter().filter(|p| is_power_pin_function(pin_name(p))).map(|p| p.net_id).collect();
    let mut out: Vec<String> = fp
        .pads
        .iter()
        .filter(|p| rails.contains(&p.net_id))
        .filter(|p| board.net_name(p.net_id).is_some_and(crate::model::is_power_net_name) || supply_pin_nets.contains(&p.net_id))
        .filter_map(|p| board.net_name(p.net_id))
        .filter(|n| !crate::model::is_ground_net_name(n))
        .map(|n| n.rsplit('/').next().unwrap_or(n).to_string())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// A supply name as a datasheet writes it: capitals and digits (`VDD`,
/// `VDDA`, `DVDD`, `VDDIO2`), perhaps ending in an `x` or `n` placeholder
/// (`VDDIOx`), that reads as a supply pin. Ground names are not.
fn datasheet_supply_name(w: &str) -> bool {
    let stem = w.strip_suffix(['x', 'n']).unwrap_or(w);
    stem.len() >= 3
        && stem.starts_with(|c: char| c.is_ascii_uppercase())
        && stem.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && is_power_pin_function(stem)
        && !crate::model::is_ground_net_name(stem)
}

/// The board's name for a datasheet supply name, or `None` when the part
/// has nothing that matches:
/// - a pin with that name (any case), spelt as the board spells it;
/// - for a placeholder (`VDDIOx`), the pins it stands for (`VDDIO2`), as
///   `VDDIO1/VDDIO2` when there are several;
/// - numbered pins (`VDD1`, `VDD_2` for `VDD`), likewise;
/// - else a supply net with that name, or with it as a word
///   (`+3V3_VDDA` for `VDDA`).
pub fn board_name(name: &str, pins: &[String], nets: &[String]) -> Option<String> {
    let u = name.to_ascii_uppercase();
    if let Some(p) = pins.iter().find(|p| p.eq_ignore_ascii_case(name)) {
        return Some(p.clone());
    }
    let numbered = |stem: &str, p: &str| {
        let pu = p.to_ascii_uppercase();
        pu.strip_prefix(stem).is_some_and(|rest| {
            let rest = rest.strip_prefix('_').unwrap_or(rest);
            !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())
        })
    };
    let stem = match name.strip_suffix(['x', 'n']) {
        Some(s) if s.len() >= 3 => s.to_ascii_uppercase(),
        _ => u.clone(),
    };
    let several: Vec<&str> = pins.iter().filter(|p| numbered(&stem, p)).map(String::as_str).collect();
    if !several.is_empty() {
        return Some(several.join("/"));
    }
    nets.iter()
        .find(|n| n.eq_ignore_ascii_case(name) || n.to_ascii_uppercase().split(|c: char| !c.is_ascii_alphanumeric()).any(|w| w == u))
        .cloned()
}

/// A sentence as the model reads it: each datasheet supply name the part
/// has under another name ([`board_name`]) is written as the board names
/// it. The pairs say what was changed. The rule's quote stays the
/// datasheet's own sentence.
pub fn for_part(text: &str, pins: &[String], nets: &[String]) -> (String, Vec<(String, String)>) {
    let mut out = String::with_capacity(text.len());
    let mut changed: Vec<(String, String)> = Vec::new();
    let mut word = String::new();
    let mut flush = |word: &mut String, out: &mut String| {
        if !word.is_empty() {
            match board_name(word, pins, nets).filter(|b| datasheet_supply_name(word) && b != word) {
                Some(b) => {
                    if !changed.iter().any(|(d, _)| d == word) {
                        changed.push((word.clone(), b.clone()));
                    }
                    out.push_str(&b);
                }
                None => out.push_str(word),
            }
            word.clear();
        }
    };
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            word.push(ch);
        } else {
            flush(&mut word, &mut out);
            out.push(ch);
        }
    }
    flush(&mut word, &mut out);
    (out, changed)
}

const SYSTEM: &str = "You read datasheets for someone laying out a printed circuit board. \
You turn a layout requirement a datasheet sentence states into rules that code checks. \
Write only what the sentence states.";

const KIND_HELP: &str = r#"Rule kinds:
- caps_per_pin: a capacitor (usually under 1 µF) at each pin of a supply, or at the one pin named. rail: the supply pin name; count: capacitors per pin, usually 1; value: the capacitance, such as "100nF"; max_mm: only if the sentence gives a distance.
- bulk_cap: a larger capacitor (1 µF or more) for a whole supply. rail; min_uf: the capacitance in µF.
- strap_pin: a pin that must be tied or pulled high or low. pin: its name or number; level: high, low or float; via: the resistor value, if given.
- rail_voltage: the allowed supply voltage. rail; min_v; max_v.

Examples, from other parts:
"Place a 100 nF capacitor next to each VDD pin." -> {"rules": [{"kind": "caps_per_pin", "rail": "VDD", "count": 1, "value": "100nF"}]}
"VBAT should be decoupled with a 0.1 µF capacitor close to the VBAT pin." -> {"rules": [{"kind": "caps_per_pin", "rail": "VBAT", "count": 1, "value": "100nF"}]}
"A 22 µF capacitor is needed on the VIN supply." -> {"rules": [{"kind": "bulk_cap", "rail": "VIN", "min_uf": 22}]}
"BOOT0 must be pulled low through a 10k resistor." -> {"rules": [{"kind": "strap_pin", "pin": "BOOT0", "level": "low", "via": "10k"}]}
"VDDA must be between 1.7 V and 3.6 V." -> {"rules": [{"kind": "rail_voltage", "rail": "VDDA", "min_v": 1.7, "max_v": 3.6}]}
"The device has 32 GPIO pins." -> {"rules": []}"#;

/// The prompt for one sentence: the part, its supply pins (or, with no
/// pin names, its supply nets), the sentence with its supply names as
/// the board names them ([`for_part`]).
pub fn sentence_messages(part: &str, supply: &[(String, Vec<String>)], nets: &[String], sentence: &Sentence) -> Vec<ChatMessage> {
    let (pins, name_by) = match (supply.is_empty(), nets.is_empty()) {
        (false, _) => {
            let list: Vec<String> = supply
                .iter()
                .map(|(n, pads)| if pads.len() == 1 { format!("{n} (pin {})", pads[0]) } else { format!("{n} ({} pins)", pads.len()) })
                .collect();
            (format!("Its supply pins on the board: {}.", list.join(", ")), "the supply pin names")
        }
        (true, false) => (format!("The board gives no supply pin names for it; its supply nets: {}.", nets.join(", ")), "the supply net names"),
        (true, true) => ("The board gives no supply pin names for it.".to_string(), "the names the sentence uses"),
    };
    let pin_names: Vec<String> = supply.iter().map(|(n, _)| n.clone()).collect();
    let (text, _) = for_part(&sentence.text, &pin_names, nets);
    let user = format!(
        "Part: {part}. {pins}\n\n{KIND_HELP}\n\nThe datasheet sentence (page {}):\n\"{text}\"\n\nWrite the rules this sentence states, as JSON {{\"rules\": [...]}}, at most {SENTENCE_RULES_MAX}. Name rails by {name_by}. Write {{\"rules\": []}} if it states none.",
        sentence.page
    );
    vec![ChatMessage::system(SYSTEM), ChatMessage::user(user)]
}

fn text_of(v: &Value, k: &str) -> Option<String> {
    match v.get(k)? {
        Value::String(s) => Some(s.trim().to_string()).filter(|s| !s.is_empty() && !matches!(s.to_lowercase().as_str(), "none" | "null" | "n/a")),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn num_of(v: &Value, k: &str) -> Option<f64> {
    match v.get(k)? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => numbers_in(s).first().copied(),
        _ => None,
    }
    .filter(|x: &f64| x.is_finite())
}

/// The numbers in a text, in order: `2.7 V to 5.5 V` gives 2.7, 5.5.
pub fn numbers_in(text: &str) -> Vec<f64> {
    let c: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        if c[i].is_ascii_digit() || (c[i] == '.' && c.get(i + 1).is_some_and(|d| d.is_ascii_digit())) {
            let mut j = i;
            while j < c.len() && (c[j].is_ascii_digit() || c[j] == '.') {
                j += 1;
            }
            let t: String = c[i..j].iter().collect();
            if let Ok(v) = t.trim_end_matches('.').parse::<f64>() {
                out.push(v);
            }
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

/// The capacitances a text names, in farads, with the number as written:
/// `100nF`, `0.1 µF`, `0.01 μf`, `4u7`. A bare `F` after a number (`4.7F`,
/// where the PDF lost the µ) is read as µF.
pub fn caps_in(text: &str) -> Vec<(f64, f64)> {
    let t = text.replace(['µ', 'μ'], "u");
    let c: Vec<char> = t.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        if !c[i].is_ascii_digit() || (i > 0 && (c[i - 1].is_ascii_alphanumeric() || c[i - 1] == '.')) {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < c.len() && (c[j].is_ascii_digit() || c[j] == '.') {
            j += 1;
        }
        let num: String = c[i..j].iter().collect();
        let mut k = j;
        while k < c.len() && c[k] == ' ' {
            k += 1;
        }
        let scale = match c.get(k).map(|x| x.to_ascii_lowercase()) {
            Some('p') => Some(1e-12),
            Some('n') => Some(1e-9),
            Some('u') => Some(1e-6),
            Some('f') => Some(0.0),
            _ => None,
        };
        let unit_at = if scale == Some(0.0) { k } else { k + 1 };
        let ends = |at: usize| c.get(at + 1).is_none_or(|x| !x.is_ascii_alphabetic());
        if let (Some(sc), Some(v)) = (scale, num.trim_end_matches('.').parse::<f64>().ok()) {
            if c.get(unit_at).is_some_and(|x| x.eq_ignore_ascii_case(&'f')) && ends(unit_at) {
                out.push((v * if sc == 0.0 { 1e-6 } else { sc }, v));
            } else if sc > 0.0 && sc < 1e-5 && c.get(k + 1).is_some_and(|x| x.is_ascii_digit()) && k == j {
                // `4u7`, `2n2`.
                let mut m = k + 1;
                while m < c.len() && c[m].is_ascii_digit() {
                    m += 1;
                }
                let frac: String = c[k + 1..m].iter().collect();
                if let Ok(v) = format!("{num}.{frac}").parse::<f64>() {
                    out.push((v * sc, v));
                }
                j = m;
            }
        }
        i = j.max(i + 1);
    }
    out
}

/// A capacitance as rules write it: `100nF`, `4.7µF`, `22pF`.
pub fn cap_text(f: f64) -> String {
    let (v, u) = if f >= 1e-6 * 0.999 { (f * 1e6, "µF") } else if f >= 1e-9 * 0.999 { (f * 1e9, "nF") } else { (f * 1e12, "pF") };
    format!("{}{u}", trim_num(v))
}

fn trim_num(x: f64) -> String {
    let s = format!("{x:.3}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// The capacitance a drafted value means, checked against the sentence:
/// one the sentence names, or (the model slipped on the unit) the
/// sentence's capacitance with the same number. `None` if neither.
fn checked_cap(value: &str, sentence: &str) -> Option<f64> {
    let said = caps_in(sentence);
    let (f, num) = *caps_in(value).first()?;
    if let Some((g, _)) = said.iter().find(|(g, _)| (g / f - 1.0).abs() < 0.01) {
        return Some(*g);
    }
    said.iter().find(|(_, n)| (n - num).abs() < 1e-9).map(|(g, _)| *g)
}

/// What a drafted rule may name: the part's pin names, pad numbers and
/// nets (in full and after the last `/`), ground left out.
pub fn part_names(board: &BoardSnapshot, fp: &Footprint) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in &fp.pads {
        let net = board.net_name(p.net_id).filter(|_| p.net_id != 0).unwrap_or_default();
        if crate::model::is_ground_net_name(net) {
            continue;
        }
        out.push(p.pad_number.clone());
        if !pin_name(p).is_empty() {
            out.push(pin_name(p).to_string());
        }
        if !net.is_empty() {
            out.push(net.to_string());
            out.push(net.rsplit('/').next().unwrap_or(net).to_string());
        }
    }
    out.sort();
    out.dedup();
    out
}

/// What a cap or voltage rule may name as its rail: the part's supply pin
/// names and supply nets ([`supply_pins`], [`supply_nets`]), nets in full
/// and by leaf.
pub fn supply_names(board: &BoardSnapshot, fp: &Footprint) -> Vec<String> {
    let mut out: Vec<String> = supply_pins(board, fp).into_iter().map(|(n, _)| n).collect();
    let nets = supply_nets(board, fp);
    for p in &fp.pads {
        if let Some(net) = board.net_name(p.net_id).filter(|_| p.net_id != 0) {
            let leaf = net.rsplit('/').next().unwrap_or(net);
            if nets.iter().any(|n| n == leaf) || is_power_pin_function(pin_name(p)) && !crate::model::is_ground_net_name(net) {
                out.push(net.to_string());
                out.push(leaf.to_string());
            }
        }
    }
    out.extend(nets);
    out.sort();
    out.dedup();
    out
}

/// The words of a text that may name a pin or net: letters, digits and
/// `_+-/`, with two capitals or more (`NRST`, `VDDA`, `+3V3`), so prose
/// (`resets`) is left out.
fn pin_words(text: &str) -> Vec<&str> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || "_+-".contains(c)))
        .map(|w| w.trim_matches(['-', '+']).trim_end_matches('-'))
        .filter(|w| w.chars().filter(|c| c.is_ascii_uppercase()).count() >= 2)
        .collect()
}

/// Whether a sentence names `name` as a word, case aside.
fn mentions(sentence: &str, name: &str) -> bool {
    pin_words(sentence).iter().any(|w| w.eq_ignore_ascii_case(name))
}

/// One rule from the model's JSON, checked against its sentence and the
/// part's names (`names` empty: any name). A cap or voltage rule's rail
/// must be one of `supply` ([`supply_names`]; empty: any of `names`), or
/// a pin or net of the part that the sentence itself names (NRST's cap),
/// so a pin the model made up is dropped; a strap may name any pin.
/// `None` when it lacks what its kind needs, names nothing on the part,
/// or states a number the sentence doesn't. A capacitance decides the
/// kind: under 1 µF a cap per pin, else a bulk cap (unless the model said
/// per pin); voltages make a rail voltage.
fn rule_of(it: &Value, sentence: &str, names: &[String], supply: &[String]) -> Option<PartRuleKind> {
    use crate::part_rules::glob_match;
    let on_part = |n: &str| !crate::model::is_ground_net_name(n) && (names.is_empty() || names.iter().any(|x| glob_match(n, x)));
    let on_supply = |n: &str| if supply.is_empty() { on_part(n) } else { !crate::model::is_ground_net_name(n) && supply.iter().any(|x| glob_match(n, x)) };
    let rail = text_of(it, "rail").filter(|r| on_supply(r) || (on_part(r) && mentions(sentence, r)));
    let max_mm = num_of(it, "max_mm").filter(|m| *m > 0.0 && numbers_in(sentence).iter().any(|n| (n - m).abs() < 1e-9));
    let kind = text_of(it, "kind")?;
    let value = text_of(it, "value");
    let cap = value.as_deref().and_then(|v| checked_cap(v, sentence));
    let cap_kind = kind == "caps_per_pin" || kind == "bulk_cap";
    let looks_cap = value.as_deref().is_some_and(|v| !caps_in(v).is_empty());
    if (cap_kind || looks_cap) && kind != "strap_pin" {
        let rail_glob = rail?;
        let bulk_uf = num_of(it, "min_uf").filter(|u| *u > 0.0).and_then(|u| checked_cap(&format!("{u}uF"), sentence)).or(cap);
        return Some(match (kind.as_str(), bulk_uf) {
            ("caps_per_pin", _) => PartRuleKind::CapsPerRailPin {
                rail_glob,
                min_count: num_of(it, "count").map_or(1, |c| c.round().clamp(1.0, 4.0) as u32),
                value: cap.map(cap_text),
                max_mm,
            },
            (_, Some(f)) if f >= 1e-6 * 0.999 => PartRuleKind::BulkCap { rail_glob, min_uf: (f * 1e6 * 1000.0).round() / 1000.0, max_mm },
            (_, Some(f)) => PartRuleKind::CapsPerRailPin { rail_glob, min_count: 1, value: Some(cap_text(f)), max_mm },
            // A bulk cap with no capacitance the sentence states.
            _ => return None,
        });
    }
    match kind.as_str() {
        "strap_pin" => {
            let level = match text_of(it, "level")?.to_lowercase().as_str() {
                "high" => StrapLevel::High,
                "low" => StrapLevel::Low,
                "float" | "floating" => StrapLevel::Float,
                _ => return None,
            };
            let pad = text_of(it, "pin").or(text_of(it, "rail")).filter(|p| on_part(p))?;
            let via = text_of(it, "via").filter(|v| numbers_in(v).iter().all(|n| numbers_in(sentence).iter().any(|m| (m - n).abs() < 1e-9)));
            Some(PartRuleKind::StrapPin { pad, level, via })
        }
        "rail_voltage" => {
            let from_value = value.as_deref().map(numbers_in).unwrap_or_default();
            let (min_v, max_v) = match (num_of(it, "min_v"), num_of(it, "max_v")) {
                (Some(a), Some(b)) => (a, b),
                _ if from_value.len() == 2 => (from_value[0].min(from_value[1]), from_value[0].max(from_value[1])),
                _ => return None,
            };
            let said = numbers_in(sentence);
            let stated = |x: f64| said.iter().any(|n| (n - x).abs() < 1e-9);
            if !(0.0..=100.0).contains(&min_v) || max_v <= min_v || max_v > 100.0 || !stated(min_v) || !stated(max_v) {
                return None;
            }
            Some(PartRuleKind::RailVoltage { rail_glob: rail?, min_v, max_v })
        }
        _ => None,
    }
}

/// Read the model's rules for one sentence, each checked against the
/// sentence, the part's names ([`part_names`]) and its supply names
/// ([`supply_names`]); quote and page come
/// from the sentence. At most [`SENTENCE_RULES_MAX`], no repeats. `None`
/// when the reply isn't JSON.
pub fn read_sentence(reply: &str, sentence: &Sentence, names: &[String], supply: &[String]) -> Option<Vec<PartRule>> {
    let (start, end) = (reply.find('{')?, reply.rfind('}')?);
    let v: Value = serde_json::from_str(reply.get(start..=end)?).ok()?;
    let items: Vec<Value> = match v.get("rules") {
        Some(Value::Array(a)) => a.clone(),
        _ if v.get("kind").is_some() => vec![v.clone()],
        _ => return None,
    };
    let mut out: Vec<PartRule> = Vec::new();
    for kind in items.iter().filter_map(|it| rule_of(it, &sentence.text, names, supply)).take(SENTENCE_RULES_MAX) {
        merge(&mut out, vec![PartRule { kind, quote: sentence.text.clone(), page: sentence.page, confirmed: false }]);
    }
    Some(out)
}

/// Whether a sentence is about capacitors: decoupling, a capacitor, a
/// bypass cap.
fn cap_sentence(text: &str) -> bool {
    let l = text.to_lowercase();
    l.contains("decoupl") || l.contains("capacitor") || l.contains("bypass cap")
}

/// The cap rules a sentence states by itself, read by code: a sentence
/// about capacitors ([`cap_sentence`]) gives a cap per pin for each pin
/// or net of the part it names (up to four; `VDD`, `VDDA`, `NRST`; ground
/// left out), supply or signal, so drafting doesn't hang on the model
/// picking each one. Its supply names are read as the board names them
/// ([`for_part`]). The value is the sentence's when it names one pin and
/// one capacitance (1 µF or more: a bulk cap); else none, for the
/// model's rules or a person to fill in.
pub fn text_rules(sentence: &Sentence, names: &[String], supply: &[String]) -> Vec<PartRule> {
    if !cap_sentence(&sentence.text) {
        return Vec::new();
    }
    let (text, _) = for_part(&sentence.text, supply, supply);
    let on_part = |w: &str| {
        !crate::model::is_ground_net_name(w)
            && !w.to_ascii_uppercase().starts_with("VSS")
            && supply.iter().chain(names).find(|n| n.eq_ignore_ascii_case(w)).is_some()
    };
    let mut pins: Vec<String> = Vec::new();
    for w in pin_words(&text) {
        let w = supply.iter().chain(names).find(|n| n.eq_ignore_ascii_case(w)).cloned().unwrap_or_else(|| w.to_string());
        if on_part(&w) && !pins.contains(&w) && pins.len() < 4 {
            pins.push(w);
        }
    }
    let mut caps: Vec<f64> = caps_in(&text).into_iter().map(|(f, _)| f).collect();
    caps.dedup_by(|a, b| (*a / *b - 1.0).abs() < 0.01);
    let one = (pins.len() == 1 && caps.len() == 1).then(|| caps[0]);
    pins.into_iter()
        .map(|rail_glob| {
            let kind = match one {
                Some(f) if f >= 1e-6 * 0.999 => PartRuleKind::BulkCap { rail_glob, min_uf: (f * 1e6 * 1000.0).round() / 1000.0, max_mm: None },
                f => PartRuleKind::CapsPerRailPin { rail_glob, min_count: 1, value: f.map(cap_text), max_mm: None },
            };
            PartRule { kind, quote: sentence.text.clone(), page: sentence.page, confirmed: false }
        })
        .collect()
}

/// Whether rule `a` says all that `b` says: the same kind on the same rail
/// or pin, and each of `b`'s details either unset or `a`'s. A cap per VDDA
/// pin of 10 nF covers a cap per VDDA pin.
pub fn covers(a: &PartRuleKind, b: &PartRuleKind) -> bool {
    use PartRuleKind::*;
    let opt = |x: &Option<String>, y: &Option<String>| y.is_none() || x == y;
    let mm = |x: &Option<f64>, y: &Option<f64>| y.is_none() || x == y;
    let same = |x: &str, y: &str| x.eq_ignore_ascii_case(y);
    match (a, b) {
        (CapsPerRailPin { rail_glob: r1, min_count: c1, value: v1, max_mm: m1 }, CapsPerRailPin { rail_glob: r2, min_count: c2, value: v2, max_mm: m2 }) => {
            same(r1, r2) && c1 >= c2 && opt(v1, v2) && mm(m1, m2)
        }
        (BulkCap { rail_glob: r1, min_uf: u1, max_mm: m1 }, BulkCap { rail_glob: r2, min_uf: u2, max_mm: m2 }) => same(r1, r2) && u1 == u2 && mm(m1, m2),
        // A cap of a stated value covers a cap per pin with none.
        (BulkCap { rail_glob: r1, .. }, CapsPerRailPin { rail_glob: r2, min_count: 1, value: None, max_mm: None }) => same(r1, r2),
        _ => a == b,
    }
}

/// Add `new` rules to `rules`: one that an earlier rule covers
/// ([`covers`]) is left out, and one that covers earlier unconfirmed rules
/// takes the first one's place (dropping the rest), so a 10 nF cap per
/// VDDA pin replaces a bare cap per VDDA pin. How many rules were added
/// or made more exact.
pub fn merge(rules: &mut Vec<PartRule>, new: Vec<PartRule>) -> usize {
    let mut n = 0;
    for r in new {
        if rules.iter().any(|x| covers(&x.kind, &r.kind)) {
            continue;
        }
        let covered: Vec<usize> = rules.iter().enumerate().filter(|(_, x)| !x.confirmed && covers(&r.kind, &x.kind)).map(|(i, _)| i).collect();
        match covered.first() {
            Some(&i) => {
                for &j in covered[1..].iter().rev() {
                    rules.remove(j);
                }
                rules[i] = r;
            }
            None => rules.push(r),
        }
        n += 1;
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sentence(page: u32, text: &str) -> Sentence {
        Sentence { n: 1, page, text: text.into() }
    }

    #[test]
    fn values_are_read_from_text_with_their_units() {
        assert_eq!(numbers_in("in the range 2.7 V to 5.5 V."), vec![2.7, 5.5]);
        let caps = |t: &str| caps_in(t).into_iter().map(|(f, _)| cap_text(f)).collect::<Vec<_>>();
        assert_eq!(caps("0.1 μf is recommended; then 0.01 µF or 0.022 uF"), vec!["100nF", "10nF", "22nF"]);
        assert_eq!(caps("a 100nF capacitor and a 4.7μF one, 4u7, 2.7 V, 50 mA"), vec!["100nF", "4.7µF", "4.7µF"]);
        assert_eq!(caps("A 4.7F capacitor"), vec!["4.7µF"]);
        assert!(caps("3.3V supply, 10 kΩ, 1 MHz").is_empty());
    }

    #[test]
    fn a_sentence_reads_into_checked_rules_with_its_quote_and_page() {
        let names: Vec<String> = ["DVDD", "VREG_VIN", "USB_OTP_VDD", "10"].iter().map(|s| s.to_string()).collect();
        let s = sentence(401, "The two DVDD pins closest to the regulator should be decoupled with a 100nF capacitor close to the pins.");
        let reply = r#"{"rules": [
            {"kind": "caps_per_pin", "rail": "DVDD", "count": 1, "value": "100nF", "max_mm": 2},
            {"kind": "caps_per_pin", "rail": "DVDD", "count": 1, "value": "100nF"}
        ]}"#;
        let r = read_sentence(reply, &s, &names, &[]).unwrap();
        assert_eq!(r.len(), 1, "{r:?}");
        assert_eq!(r[0].kind, PartRuleKind::CapsPerRailPin { rail_glob: "DVDD".into(), min_count: 1, value: Some("100nF".into()), max_mm: None });
        assert_eq!((r[0].page, r[0].confirmed, r[0].quote.as_str()), (401, false, s.text.as_str()));
        let read = |reply: &str, text: &str| read_sentence(reply, &sentence(1, text), &names, &[]).unwrap().into_iter().map(|r| r.kind).collect::<Vec<_>>();
        // The unit slipped: the sentence's 4.7 µF.
        assert_eq!(
            read(r#"{"rules":[{"kind":"caps_per_pin","rail":"DVDD","value":"4.7nF"}]}"#, "The far DVDD pin should be decoupled with a 4.7μF capacitor."),
            vec![PartRuleKind::CapsPerRailPin { rail_glob: "DVDD".into(), min_count: 1, value: Some("4.7µF".into()), max_mm: None }]
        );
        // A "bulk" 100 nF cap is a decoupling cap; a voltage rule holding a cap is a cap rule.
        let usb = "USB_OTP_VDD should be decoupled with a 100nF capacitor.";
        let per_pin = vec![PartRuleKind::CapsPerRailPin { rail_glob: "USB_OTP_VDD".into(), min_count: 1, value: Some("100nF".into()), max_mm: None }];
        assert_eq!(read(r#"{"rules":[{"kind":"bulk_cap","rail":"USB_OTP_VDD","value":"100nF"}]}"#, usb), per_pin);
        assert_eq!(read(r#"{"rules":[{"kind":"rail_voltage","rail":"USB_OTP_VDD","value":"0.1 µF"}]}"#, usb), per_pin);
        assert_eq!(
            read(r#"{"rules":[{"kind":"bulk_cap","rail":"VREG_VIN","value":"4.7F"}]}"#, "A 4.7F capacitor goes on VREG_VIN."),
            vec![PartRuleKind::BulkCap { rail_glob: "VREG_VIN".into(), min_uf: 4.7, max_mm: None }]
        );
        // A range in `value`, stated by the sentence; one it doesn't state is dropped.
        let vin = "VREG_VIN should be in the range 2.7 V to 5.5 V.";
        assert_eq!(
            read(r#"{"rules":[{"kind":"rail_voltage","rail":"VREG_VIN","value":"2.7 V to 5.5 V"}]}"#, vin),
            vec![PartRuleKind::RailVoltage { rail_glob: "VREG_VIN".into(), min_v: 2.7, max_v: 5.5 }]
        );
        assert!(read(r#"{"rules":[{"kind":"rail_voltage","rail":"DVDD","value":"1.7 V to 3.6 V"}]}"#, vin).is_empty());
        // Rails not on the part, ground, a value the sentence doesn't state, a strap with no level.
        assert!(read(r#"{"rules":[{"kind":"caps_per_pin","rail":"VCCIO","value":"100nF"},{"kind":"caps_per_pin","rail":"GND"}]}"#, usb).is_empty());
        assert_eq!(
            read(r#"{"rules":[{"kind":"caps_per_pin","rail":"DVDD","value":"10nF"}]}"#, "Each DVDD pin should have a good bypass capacitor."),
            vec![PartRuleKind::CapsPerRailPin { rail_glob: "DVDD".into(), min_count: 1, value: None, max_mm: None }]
        );
        assert!(read(r#"{"rules":[{"kind":"strap_pin","pin":"RUN"}]}"#, usb).is_empty());
        assert_eq!(read_sentence("no json", &s, &names, &[]), None);
        let mut all = Vec::new();
        let first = read_sentence(reply, &s, &names, &[]).unwrap();
        assert_eq!(merge(&mut all, first.clone()), 1);
        assert_eq!(merge(&mut all, first), 0);
    }

    #[test]
    fn the_prompt_lists_supply_pins_and_the_sentence() {
        let s = sentence(402, "A 4.7F capacitor should be connected between VREG_VIN and ground.");
        let m = sentence_messages("RP2350A", &[("DVDD".into(), vec!["10".into(), "32".into()]), ("ADC_AVDD".into(), vec!["59".into()])], &[], &s);
        let u = &m[1].content;
        assert!(u.contains("DVDD (2 pins), ADC_AVDD (pin 59)"), "{u}");
        assert!(u.contains("(page 402):\n\"A 4.7F capacitor"));
        assert_eq!(sentence_schema()["properties"]["rules"]["maxItems"], 2);
    }

    #[test]
    fn datasheet_supply_names_become_the_boards() {
        let pins: Vec<String> = ["VDD", "VDDA", "VDDIO2"].iter().map(|s| s.to_string()).collect();
        let none: Vec<String> = Vec::new();
        // Same name: unchanged. A placeholder: the pin it stands for.
        let (t, c) = for_part("Each pair (VDD /VSS , VDDA /VSSA etc.) must be decoupled.", &pins, &none);
        assert_eq!((t.as_str(), c.len()), ("Each pair (VDD /VSS , VDDA /VSSA etc.) must be decoupled.", 0));
        let (t, c) = for_part("Above VDDIOx + 0.3 V the pull-ups must be off.", &pins, &none);
        assert_eq!(t, "Above VDDIO2 + 0.3 V the pull-ups must be off.");
        assert_eq!(c, vec![("VDDIOx".to_string(), "VDDIO2".to_string())]);
        // Case, numbered pins, nets when the pins have no names.
        assert_eq!(board_name("VDD", &["Vdd".into()], &none).as_deref(), Some("Vdd"));
        assert_eq!(board_name("VDD", &["VDD_1".into(), "VDD2".into(), "VDDA".into()], &none).as_deref(), Some("VDD_1/VDD2"));
        let nets: Vec<String> = ["+3V3".into(), "+3V3_VDDA".into()].to_vec();
        assert_eq!(board_name("VDDA", &[], &nets).as_deref(), Some("+3V3_VDDA"));
        assert_eq!(board_name("VDD", &[], &nets), None);
        let (t, _) = for_part("Decouple VDDA with 10 nF + 1 µF; VDD needs 100 nF.", &[], &nets);
        assert_eq!(t, "Decouple +3V3_VDDA with 10 nF + 1 µF; VDD needs 100 nF.");
        // The prompt reads the adjusted sentence and names the nets; numbers stay.
        let s = sentence(70, "The 10 nF capacitor on VDDA should be placed as close as possible to the chip.");
        let u = &sentence_messages("STM32F030", &[], &nets, &s)[1].content;
        assert!(u.contains("supply nets: +3V3, +3V3_VDDA") && u.contains("on +3V3_VDDA should") && u.contains("by the supply net names"), "{u}");
        let names: Vec<String> = vec!["+3V3_VDDA".into()];
        let r = read_sentence(r#"{"rules":[{"kind":"caps_per_pin","rail":"+3V3_VDDA","value":"10nF"}]}"#, &s, &names, &[]).unwrap();
        assert_eq!(r[0].quote, s.text, "the quote is the datasheet's own sentence");
    }

    /// An LQFP48 STM32F030 named from its pinout, pads otherwise unnamed:
    /// VDD on +3V3, VDDA on +3V3A, and PA7 on a signal net with a cap to
    /// ground (which makes that net a rail).
    fn stm32() -> (BoardSnapshot, Footprint) {
        use crate::model::{LayerId, Pad, PadShape};
        let mut b = BoardSnapshot::default();
        for (id, n) in [(1, "GND"), (2, "+3V3"), (3, "+3V3A"), (4, "Net-(U1-PA7)"), (5, "Net-(U1-NRST)")] {
            b.nets.insert(id, n.into());
        }
        let pad = |r: &str, n: &str, net: u32, name: &str| Pad {
            id: 0,
            footprint_ref: r.into(),
            pad_number: n.into(),
            net_id: net,
            local_position: [0.0, 0.0],
            local_rotation_deg: 0.0,
            position: [0.0, 0.0],
            size_mm: [0.3, 1.0],
            rotation_deg: 0.0,
            shape: PadShape::Rect,
            layers: vec![LayerId::FCu],
            pin_function: name.into(),
        };
        let part = |r: &str, pads: Vec<Pad>| Footprint {
            reference: r.into(),
            kicad_uuid: None,
            value: String::new(),
            position: [0.0, 0.0],
            rotation_deg: 0.0,
            layer: LayerId::FCu,
            pads,
            graphics: vec![],
            locked: false,
            group: None,
        };
        let nets = [(1, 2), (24, 2), (48, 2), (9, 3), (8, 1), (23, 1), (47, 1), (17, 4), (7, 5)];
        let board_pads: Vec<Pad> = (1..=48).map(|n| pad("U1", &n.to_string(), nets.iter().find(|x| x.0 == n).map_or(0, |x| x.1), "")).collect();
        b.footprints.insert("U1".into(), part("U1", board_pads));
        b.footprints.insert("C1".into(), part("C1", vec![pad("C1", "1", 4, ""), pad("C1", "2", 1, "")]));
        b.footprints.insert("C2".into(), part("C2", vec![pad("C2", "1", 3, ""), pad("C2", "2", 1, "")]));
        b.footprints.insert("C3".into(), part("C3", vec![pad("C3", "1", 5, ""), pad("C3", "2", 1, "")]));
        let names: BTreeMap<String, String> = [("1", "VDD"), ("24", "VDD"), ("48", "VDD"), ("9", "VDDA"), ("8", "VSSA"), ("23", "VSS"), ("47", "VSS"), ("17", "PA7"), ("7", "NRST")]
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect();
        let pins = crate::part_rules::PinMap { from: String::new(), names };
        let fp = crate::part_rules::with_pin_names(&b.footprints["U1"], Some(&pins)).into_owned();
        (b, fp)
    }

    #[test]
    fn only_supply_pins_are_offered_and_a_cap_rule_needs_one() {
        let (b, fp) = stm32();
        assert!(rail_nets(&b).contains(&4), "PA7's capped net counts as a rail");
        let supply: Vec<String> = supply_pins(&b, &fp).into_iter().map(|(n, _)| n).collect();
        assert_eq!(supply, vec!["VDD", "VDDA"]);
        assert_eq!(supply_nets(&b, &fp), vec!["+3V3", "+3V3A"]);
        let rails = supply_names(&b, &fp);
        assert!(rails.contains(&"VDDA".to_string()) && rails.contains(&"+3V3".to_string()) && !rails.iter().any(|r| r.contains("PA7")), "{rails:?}");
        // A cap per PA7 pin is dropped; VDD's is kept; a strap may name PA7.
        let names = part_names(&b, &fp);
        let s = sentence(42, "Each power supply pair (VDD /VSS , VDDA /VSSA etc.) must be decoupled with filtering ceramic capacitors as shown above.");
        let reply = r#"{"rules":[{"kind":"caps_per_pin","rail":"PA7"},{"kind":"caps_per_pin","rail":"VDD"}]}"#;
        let kinds: Vec<PartRuleKind> = read_sentence(reply, &s, &names, &rails).unwrap().into_iter().map(|r| r.kind).collect();
        assert_eq!(kinds, vec![PartRuleKind::CapsPerRailPin { rail_glob: "VDD".into(), min_count: 1, value: None, max_mm: None }]);
        let strap = read_sentence(r#"{"rules":[{"kind":"strap_pin","pin":"PA7","level":"low"}]}"#, &sentence(1, "PA7 must be pulled low."), &names, &rails).unwrap();
        assert_eq!(strap.len(), 1);
    }

    #[test]
    fn the_stm32_sentences_draft_vdd_vdda_and_nrst_once_each() {
        let (b, fp) = stm32();
        let (names, supply) = (part_names(&b, &fp), supply_names(&b, &fp));
        let s1 = sentence(42, "Figure 13. Power supply scheme Caution: Each power supply pair (VDD /VSS , VDDA /VSSA etc.) must be decoupled with filtering ceramic capacitors as shown above.");
        let s3 = sentence(67, "DS9773 Rev 5 67/93 STM32F030x4/x6/x8/xC Electrical characteristics 75 Figure 22. Recommended NRST pin protection 1. The external capacitor protects the device against parasitic resets.");
        let s6 = sentence(70, "The 10 nF capacitor should be ceramic (good quality) and it should be placed as close as possible to the chip.");
        let s7 = sentence(62, "3. To sustain a voltage higher than VDDIOx + 0.3 V, the internal pull-up/pull-down resistors must be disabled.");
        // Code alone: [1] names VDD and VDDA (VSS and VSSA are ground), [3] NRST.
        let kinds = |rules: &[PartRule]| rules.iter().map(|r| r.kind.clone()).collect::<Vec<_>>();
        let cap = |rail: &str, value: Option<&str>| PartRuleKind::CapsPerRailPin { rail_glob: rail.into(), min_count: 1, value: value.map(Into::into), max_mm: None };
        assert_eq!(kinds(&text_rules(&s1, &names, &supply)), vec![cap("VDD", None), cap("VDDA", None)]);
        assert_eq!(kinds(&text_rules(&s3, &names, &supply)), vec![cap("NRST", None)]);
        assert!(text_rules(&s6, &names, &supply).is_empty(), "names no pin");
        assert!(text_rules(&s7, &names, &supply).is_empty(), "not about caps");
        // The draft as the viewer runs it, with the model's replies from
        // the hosted run: VDDA bare from [1] (and a made-up PA7), 10 nF VDDA
        // from [6]. NRST may be named because [3] names it.
        let mut all = Vec::new();
        for (s, reply) in [
            (&s1, r#"{"rules":[{"kind":"caps_per_pin","rail":"VDDA"},{"kind":"caps_per_pin","rail":"PA7"}]}"#),
            (&s3, r#"{"rules":[{"kind":"caps_per_pin","rail":"NRST","value":"100nF"}]}"#),
            (&s6, r#"{"rules":[{"kind":"caps_per_pin","rail":"VDDA","value":"10nF"}]}"#),
        ] {
            let mut new = text_rules(s, &names, &supply);
            new.extend(read_sentence(reply, s, &names, &supply).unwrap());
            merge(&mut all, new);
        }
        assert_eq!(kinds(&all), vec![cap("VDD", None), cap("VDDA", Some("10nF")), cap("NRST", None)], "100 nF isn't in [3], so NRST stays bare");
        assert_eq!(all[1].page, 70, "the exact rule brings its own quote");
        // A confirmed rule is not replaced.
        let mut kept = vec![PartRule { confirmed: true, ..text_rules(&s1, &names, &supply)[1].clone() }];
        assert_eq!(merge(&mut kept, read_sentence(r#"{"rules":[{"kind":"caps_per_pin","rail":"VDDA","value":"10nF"}]}"#, &s6, &names, &supply).unwrap()), 1);
        assert_eq!(kept.len(), 2);
    }
}
