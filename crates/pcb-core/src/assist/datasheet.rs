//! Datasheet text for part tables (SPEC 14.8a): split into sections by
//! headings and pages, ranked by keywords (and, in the viewer, by meaning
//! with an embedding model), then cut into numbered sentences for the
//! model to cite.
//!
//! Text comes from pdf.js in the browser, one string per page with a line
//! break per text line. Sections never cross a page, so every sentence
//! keeps the page it came from.

use serde::{Deserialize, Serialize};

/// One PDF page's text (pages count from 1, as the PDF numbers them).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Page {
    pub page: u32,
    pub text: String,
}

/// A run of text under one heading, on one page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Section {
    pub page: u32,
    pub heading: String,
    pub text: String,
}

impl Section {
    /// The text an embedding model reads: heading, then the start of the
    /// text.
    pub fn embed_text(&self) -> String {
        let mut t = format!("{}. {}", self.heading, self.text);
        if t.len() > EMBED_CHARS {
            let cut = (0..=EMBED_CHARS).rev().find(|i| t.is_char_boundary(*i)).unwrap_or(0);
            t.truncate(cut);
        }
        t
    }
}

/// One sentence the model drafts from, numbered in the order shown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sentence {
    pub n: usize,
    pub page: u32,
    pub text: String,
}

/// Sections longer than this are split at a sentence end.
pub const SECTION_CHARS: usize = 1500;
/// What the embedding model reads of a section.
pub const EMBED_CHARS: usize = 1000;
/// Sections ranked by meaning: the best this many by keywords.
pub const EMBED_CANDIDATES: usize = 48;
/// The sentences drafted from, one model request each: the default model
/// takes 2–5 s a sentence, and long prompts back to back have reset a
/// small GPU.
pub const DRAFT_SENTENCES: usize = 12;

/// What the embedding model compares sections with.
pub const MEANING_QUERIES: [&str; 4] = [
    "Decouple each power supply pin with a 100 nF capacitor placed close to the pin.",
    "Each VCC pin should have a bypass capacitor; use one capacitor per power pin.",
    "Recommended operating conditions: supply voltage minimum and maximum.",
    "Strapping pin pulled up or pulled down with a resistor to select the boot mode.",
];

/// A heading line: `6.1.3. Digital core supply (DVDD)`, `11 Power Supply
/// Recommendations`, `12.1 Layout Guidelines`.
fn is_heading(line: &str) -> bool {
    let l = line.trim();
    if l.len() < 4 || l.len() > 90 || l.ends_with('.') || l.ends_with(',') {
        return false;
    }
    let num: String = l.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    if num.is_empty() || !num.starts_with(|c: char| c.is_ascii_digit()) || num.split('.').filter(|p| !p.is_empty()).count() > 4 {
        return false;
    }
    // A section number is small: `11`, `6.1.3`; not `2024` or `3.3`.
    if num.split('.').filter(|p| !p.is_empty()).any(|p| p.len() > 2) {
        return false;
    }
    let rest = l[num.len()..].trim_start();
    rest.len() >= 3 && l[num.len()..].starts_with(' ') && rest.starts_with(|c: char| c.is_ascii_uppercase()) && rest.chars().filter(|c| c.is_alphabetic()).count() >= 3
}

/// Split pages into sections at headings, and long sections at a sentence
/// end. A page that starts mid-section carries the heading on.
pub fn split_sections(pages: &[Page]) -> Vec<Section> {
    let mut out = Vec::new();
    let mut heading = String::new();
    for p in pages {
        let mut text = String::new();
        let mut flush = |heading: &str, text: &mut String| {
            let t = squash(text);
            for chunk in chunks(&t, SECTION_CHARS) {
                if chunk.chars().filter(|c| c.is_alphabetic()).count() >= 20 {
                    out.push(Section { page: p.page, heading: heading.to_string(), text: chunk });
                }
            }
            text.clear();
        };
        for line in p.text.lines() {
            if is_heading(line) {
                flush(&heading, &mut text);
                heading = line.trim().to_string();
            } else {
                text.push_str(line.trim());
                text.push('\n');
            }
        }
        flush(&heading, &mut text);
    }
    out
}

/// Lines joined with spaces, hyphenated breaks joined up, runs of spaces
/// made one, split supply names joined ([`join_split_names`]).
fn squash(text: &str) -> String {
    let mut s = String::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if s.ends_with('-') && line.starts_with(|c: char| c.is_lowercase()) {
            s.pop();
        } else if !s.is_empty() {
            s.push(' ');
        }
        s.push_str(line);
    }
    join_split_names(&s.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// The subscripts of supply names (`V DD`, `V SSA`, `V REF+`).
const SUBSCRIPTS: [&str; 10] = ["DD", "SS", "CC", "EE", "REF", "BAT", "CORE", "BUS", "CAP", "IN"];

/// Supply names whose subscript the PDF set apart: `V DD /V SS` reads
/// `VDD /VSS`, `V DDIOx` reads `VDDIOx`, `V REF+` reads `VREF+`. A lone
/// `V` joins the capitals after it (two or more, then perhaps a digit or
/// an `x` placeholder). After a number it joins only a supply's subscript
/// ([`SUBSCRIPTS`]): `15 V SS` in a pinout row joins, `3.3 V DC` stays.
pub fn join_split_names(text: &str) -> String {
    let c: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < c.len() {
        out.push(c[i]);
        let lone_v = c[i] == 'V' && (i == 0 || !c[i - 1].is_alphanumeric()) && c.get(i + 1) == Some(&' ');
        let after_number = c[..i].iter().rev().find(|ch| **ch != ' ').is_some_and(|ch| ch.is_ascii_digit());
        if lone_v {
            let mut j = i + 2;
            while j < c.len() && (c[j].is_ascii_uppercase() || (j > i + 2 && c[j].is_ascii_digit())) {
                j += 1;
            }
            let capitals = j - (i + 2);
            if c.get(j) == Some(&'x') {
                j += 1;
            }
            // After a number (`15 V SS` in a pinout row), only a supply's
            // subscript joins, so `3.3 V DC` stays.
            let run: String = c[i + 2..i + 2 + capitals].iter().collect();
            let subscript = SUBSCRIPTS.iter().any(|s| run.starts_with(s));
            if capitals >= 2 && c.get(j).is_none_or(|ch| !ch.is_alphanumeric()) && (!after_number || subscript) {
                // Drop the space: the next turn pushes the name.
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn chunks(text: &str, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for s in sentences_of(text) {
        if !cur.is_empty() && cur.len() + s.len() + 1 > max {
            out.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(&s);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Sentences: split after a `.`, `!` or `?` followed by a space and a
/// capital, a digit or a bullet. Decimal points (`0.1 µF`) and
/// abbreviations followed by lower case (`e.g. to`) don't end one.
pub fn sentences_of(text: &str) -> Vec<String> {
    let c: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < c.len() {
        if matches!(c[i], '.' | '!' | '?') && i + 2 < c.len() && c[i + 1] == ' ' && (c[i + 2].is_uppercase() || c[i + 2].is_ascii_digit() || c[i + 2] == '•') {
            // `Section 6.3. Core` and `Fig. 3` stay whole when short.
            let s: String = c[start..=i].iter().collect();
            let word: String = c[..i].iter().rev().take_while(|ch| !ch.is_whitespace()).collect::<Vec<_>>().into_iter().rev().collect();
            let numbered = word.chars().all(|ch| ch.is_ascii_digit() || ch == '.') && !word.is_empty();
            if !numbered && !matches!(word.as_str(), "Fig" | "No" | "Sec" | "approx" | "vs" | "Ref") {
                out.push(s.trim().to_string());
                start = i + 1;
            }
        }
        i += 1;
    }
    let rest: String = c[start..].iter().collect();
    if !rest.trim().is_empty() {
        out.push(rest.trim().to_string());
    }
    out
}

/// Keyword weights for ranking (lower case).
const KEYWORDS: &[(&str, f64)] = &[
    ("decoupl", 3.0),
    // "bypass" alone is often a register bit (a bypassed synchroniser).
    ("bypass cap", 3.0),
    ("bypass", 0.5),
    ("capacitor", 2.0),
    ("100nf", 2.0),
    ("100 nf", 2.0),
    ("0.1 µf", 2.0),
    ("0.1µf", 2.0),
    ("0.1 uf", 2.0),
    ("µf", 1.0),
    ("each power", 2.0),
    ("power pin", 2.0),
    ("supply pin", 2.0),
    ("close to", 1.0),
    ("vdd", 0.5),
    ("vcc", 0.5),
    ("power supply", 1.0),
    ("recommended operating", 2.0),
    ("strap", 2.0),
    ("pull-up", 1.0),
    ("pull-down", 1.0),
    ("boot", 0.3),
    ("layout", 0.5),
];

/// A section's keyword score: weighted hits (at most three of a word),
/// over the square root of its length in 500-character steps.
pub fn keyword_score(s: &Section) -> f64 {
    let t = format!("{} {}", s.heading, s.text).to_lowercase().replace('μ', "µ");
    let hits: f64 = KEYWORDS.iter().map(|(k, w)| w * t.matches(k).count().min(3) as f64).sum();
    hits / (t.len() as f64 / 500.0 + 1.0).sqrt()
}

/// Section indices, best first, by keyword score alone.
pub fn rank_by_keywords(sections: &[Section]) -> Vec<usize> {
    let mut idx: Vec<(usize, f64)> = sections.iter().enumerate().map(|(i, s)| (i, keyword_score(s))).filter(|(_, k)| *k > 0.0).collect();
    idx.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    idx.into_iter().map(|(i, _)| i).collect()
}

pub fn cosine(a: &[f32], b: &[f32]) -> f64 {
    let (mut d, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
    for (x, y) in a.iter().zip(b) {
        d += *x as f64 * *y as f64;
        na += (*x as f64).powi(2);
        nb += (*y as f64).powi(2);
    }
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        d / (na.sqrt() * nb.sqrt())
    }
}

/// Re-rank keyword candidates by meaning: each candidate's keyword score
/// (scaled to 0–1 over the candidates) plus its best cosine to the
/// [`MEANING_QUERIES`]. `vectors` holds the candidates' vectors in order,
/// then the queries'.
pub fn rank_by_meaning(sections: &[Section], candidates: &[usize], vectors: &[Vec<f32>]) -> Vec<usize> {
    let n = candidates.len();
    if vectors.len() != n + MEANING_QUERIES.len() {
        return candidates.to_vec();
    }
    let queries = &vectors[n..];
    let top = candidates.iter().map(|i| keyword_score(&sections[*i])).fold(0.0, f64::max).max(1e-9);
    let mut scored: Vec<(usize, f64)> = candidates
        .iter()
        .enumerate()
        .map(|(k, i)| {
            let meaning = queries.iter().map(|q| cosine(&vectors[k], q)).fold(0.0, f64::max);
            (*i, keyword_score(&sections[*i]) / top + meaning)
        })
        .collect();
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    scored.into_iter().map(|(i, _)| i).collect()
}

/// Whether a sentence may state a rule this table can hold: a cap (by
/// name or value), a pull resistor or strap, or a supply range. Figure
/// text (runs of single letters, `D V D D`) is left out.
pub fn rule_like(s: &str) -> bool {
    let l = s.to_lowercase().replace('μ', "µ");
    let words: Vec<&str> = l.split_whitespace().collect();
    if words.len() < 5 || words.iter().filter(|w| w.chars().count() == 1).count() * 4 > words.len() {
        return false;
    }
    let cap_value = |i: usize| {
        let w = words[i].trim_matches(|c: char| !c.is_alphanumeric() && c != 'µ' && c != '.');
        let unit = |u: &str| w.ends_with(u) && w[..w.len() - u.len()].parse::<f64>().is_ok();
        unit("nf") || unit("µf") || unit("uf") || unit("pf") || (matches!(w, "nf" | "µf" | "uf") && i > 0 && words[i - 1].parse::<f64>().is_ok())
    };
    let signal = ["capacitor", "decoupl", "bypass cap", "pull-up", "pullup", "pull-down", "pulldown", "pulled", "strap", "tied to"].iter().any(|k| l.contains(k))
        || (0..words.len()).any(cap_value)
        || (l.contains("range") && l.contains(" v"));
    signal && !l.contains("register")
}

/// The sentences to draft from: rule-like sentences of the ranked
/// sections, best section first, at most [`DRAFT_SENTENCES`]. Repeated
/// sentences (page furniture) are left out.
pub fn draft_sentences(sections: &[Section], ranked: &[usize]) -> Vec<Sentence> {
    let mut out: Vec<Sentence> = Vec::new();
    'sections: for &i in ranked {
        let s = &sections[i];
        for t in sentences_of(&s.text) {
            if t.len() < 20 || t.len() > 400 || !rule_like(&t) || out.iter().any(|o| o.text == t) {
                continue;
            }
            if out.len() >= DRAFT_SENTENCES {
                break 'sections;
            }
            out.push(Sentence { n: out.len() + 1, page: s.page, text: t });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pages() -> Vec<Page> {
        vec![
            Page { page: 12, text: "RP2350 Datasheet\n2.1. Registers\nThe BOOT register selects the boot mode.\nIt has 32 bits of state that are reset\nat power-on.\nBootrom\n11".into() },
            Page {
                page: 401,
                text: "RP2350 Datasheet\n6.1.3. Digital core supply (DVDD)\nThe chip's core digital logic is powered by DVDD, which should be at a nominal 1.1 V. If the on-chip core voltage regulator is used, the two DVDD pins closest to the regulator should be decoupled with a 100nF capacitor close to the pins. The DVDD pin furthest from the regulator should be decoupled with a 4.7µF capacitor close to the pin.\n6.1.4. USB PHY and OTP supply (USB_OTP_VDD)\nUSB_OTP_VDD supplies the chip's USB PHY and OTP memory, and should be powered at a nominal 3.3 V.\nPower\n400".into(),
            },
            Page {
                page: 13,
                text: "11 Power Supply Recommendations\nEach VCC pin should have a good bypass capacitor to prevent power disturbance. For devices with a single\nsupply, 0.1 µF is recommended; if there are multiple VCC pins, then 0.01 µF or 0.022 µF is recommended for each\npower pin.\n12 Layout\n12.1 Layout Guidelines\nWhen using multiple bit logic devices inputs should never float.".into(),
            },
        ]
    }

    #[test]
    fn headings_split_sections_and_pages_are_kept() {
        assert!(is_heading("6.1.3. Digital core supply (DVDD)"));
        assert!(is_heading("11 Power Supply Recommendations"));
        assert!(is_heading("12.1 Layout Guidelines"));
        assert!(!is_heading("2024 was a year"));
        assert!(!is_heading("3.3 V is the nominal supply."));
        assert!(!is_heading("400"));
        let s = split_sections(&pages());
        let dvdd = s.iter().find(|x| x.heading.contains("DVDD")).unwrap();
        assert_eq!(dvdd.page, 401);
        assert!(dvdd.text.contains("decoupled with a 100nF capacitor"));
        let vcc = s.iter().find(|x| x.heading.starts_with("11 ")).unwrap();
        assert_eq!(vcc.page, 13);
        assert!(vcc.text.contains("for each power pin."), "{}", vcc.text);
    }

    #[test]
    fn sentences_keep_decimals_and_ranking_finds_the_decoupling_text() {
        let t = "For devices with a single supply, 0.1 µF is recommended; if there are multiple VCC pins, then 0.01 µF is recommended for each power pin. See Section 6.3. Core voltage regulator for details. A 4.7µF capacitor goes here.";
        let s = sentences_of(t);
        assert_eq!(s.len(), 3, "{s:?}");
        assert!(s[0].ends_with("each power pin."));
        let sections = split_sections(&pages());
        let ranked = rank_by_keywords(&sections);
        let top: Vec<&str> = ranked.iter().take(2).map(|i| sections[*i].heading.as_str()).collect();
        assert!(top.iter().any(|h| h.contains("DVDD")) && top.iter().any(|h| h.starts_with("11 ")), "{top:?}");
        let sent = draft_sentences(&sections, &ranked);
        assert!(sent.iter().any(|x| x.page == 401 && x.text.starts_with("If the on-chip core voltage regulator is used")));
        assert!(sent.iter().any(|x| x.page == 13 && x.text.contains("for each power pin")));
        assert!(sent.iter().enumerate().all(|(i, x)| x.n == i + 1));
        // The register text has no rule in it.
        assert!(!sent.iter().any(|x| x.page == 12));
        assert!(rule_like("For devices with a single supply, 0.1 μf is recommended for each power pin."));
        assert!(rule_like("VREG_VIN should be in the range 2.7 V to 5.5 V."));
        assert!(!rule_like("Synchronisers are bypassed by setting the corresponding bit in INPUT_SYNC_BYPASS."));
        assert!(!rule_like("Figure 23. D V D D DVDD 2.7V to 5.5V supply 4.7μF GND"));
    }

    #[test]
    fn meaning_reranks_candidates() {
        let sections = split_sections(&pages());
        let cands = rank_by_keywords(&sections);
        let n = cands.len();
        // The last candidate is the closest in meaning to every query.
        let mut v: Vec<Vec<f32>> = (0..n).map(|k| if k == n - 1 { vec![1.0, 0.0] } else { vec![0.0, 1.0] }).collect();
        v.extend(MEANING_QUERIES.iter().map(|_| vec![1.0, 0.0]));
        let r = rank_by_meaning(&sections, &cands, &v);
        assert_eq!(r[0], cands[n - 1]);
        assert_eq!(rank_by_meaning(&sections, &cands, &v[..2]), cands, "a short answer keeps the keyword order");
    }

    #[test]
    fn split_supply_names_are_joined() {
        // STM32F030 (DS9773) text as pdf.js gives it.
        assert_eq!(
            join_split_names("Each power supply pair (V DD /V SS , V DDA /V SSA etc.) must be decoupled"),
            "Each power supply pair (VDD /VSS , VDDA /VSSA etc.) must be decoupled"
        );
        assert_eq!(join_split_names("higher than V DDIOx + 0.3 V, the pull-ups"), "higher than VDDIOx + 0.3 V, the pull-ups");
        assert_eq!(join_split_names("V REF+ and V DD2 pins"), "VREF+ and VDD2 pins");
        // Units and single letters stay.
        assert_eq!(join_split_names("at 3.3 V DC, V A and V 1"), "at 3.3 V DC, V A and V 1");
        assert_eq!(join_split_names("63 47 32 15 V SS S - - Ground"), "63 47 32 15 VSS S - - Ground");
        let s = split_sections(&[Page { page: 42, text: "Caution: Each pair (V DD /V SS ) must be decoupled.".into() }]);
        assert!(s[0].text.contains("(VDD /VSS )"), "{s:?}");
    }
}
