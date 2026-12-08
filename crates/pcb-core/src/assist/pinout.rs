//! Pin names from a datasheet's pinout table (SPEC 14.8a), for parts
//! whose pads carry no pin names, or other names than the datasheet's.
//!
//! A pinout table gives each pin's number in each package and its name:
//! ST's `1 1 - - VDD S - - Complementary power supply` (LQFP64, LQFP48,
//! LQFP32, TSSOP20 columns), TI's `7 VCC — Power Pin` (one column). Code
//! reads the rows from pdf.js's text, picks the column the board's
//! footprint fits (its pads, and where its supply and ground pins sit on
//! the board's nets), and names each pad from it.

use std::collections::BTreeMap;

use super::datasheet::{join_split_names, Page};
use crate::model::{is_ground_net_name, BoardSnapshot, Footprint};
pub use crate::part_rules::PinMap;
use crate::part_rules::pin_name;
use crate::placement::{is_power_pin_function, rail_nets};

/// A pinout table: its package columns (one unnamed column when the
/// table names none) and its rows.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Pinout {
    pub packages: Vec<String>,
    /// Each pin's name and its number per package (`None`: not in it).
    pub rows: Vec<PinRow>,
    /// The first page of the table.
    pub page: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PinRow {
    pub name: String,
    pub numbers: Vec<Option<String>>,
}

/// Words that mark a page as holding a pinout table.
fn pinout_page(text: &str) -> bool {
    let l = text.to_lowercase();
    ["pin definitions", "pin functions", "pin descriptions", "pin description", "pin assignments", "pinout", "pin configuration"]
        .iter()
        .any(|k| l.contains(k))
}

const FAMILIES: [&str; 27] = [
    "LQFP", "TQFP", "UFQFPN", "VFQFPN", "QFPN", "VQFN", "WQFN", "UQFN", "QFN", "UFDFPN", "DFN", "HTSSOP", "TSSOP", "SSOP", "SOIC", "SOP", "SO",
    "PDIP", "DIP", "MSOP", "QFP", "LGA", "WLCSP", "UFBGA", "LFBGA", "TFBGA", "BGA",
];

/// A package name with its pin count: `LQFP48`, `QFN-60`, `TSSOP20`.
fn package(word: &str) -> Option<(String, u32)> {
    let w = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    let fam = FAMILIES.iter().find(|f| w.to_ascii_uppercase().starts_with(*f))?;
    let n = w[fam.len()..].trim_start_matches('-');
    let count: u32 = n.parse().ok()?;
    Some((format!("{fam}{count}"), count))
}

/// The pin count a package name ends in.
pub fn package_pins(name: &str) -> Option<u32> {
    package(name).map(|(_, n)| n)
}

/// The table's package columns: the longest run of lines that hold only
/// package names (`LQFP64` / `LQFP48` / `LQFP32` / `TSSOP20`), so a note
/// naming a package elsewhere on the page doesn't count.
fn header(lines: &[&str]) -> Vec<String> {
    let mut best: Vec<String> = Vec::new();
    let mut run: Vec<String> = Vec::new();
    for l in lines {
        let words: Vec<&str> = l.split_whitespace().collect();
        let names: Vec<String> = words.iter().filter_map(|w| package(w).map(|p| p.0)).collect();
        if !words.is_empty() && names.len() == words.len() {
            run.extend(names);
        } else if !l.trim().is_empty() {
            if run.len() > best.len() {
                best = std::mem::take(&mut run);
            }
            run.clear();
        }
    }
    if run.len() > best.len() {
        best = run;
    }
    let mut seen = Vec::new();
    for p in best {
        if !seen.contains(&p) {
            seen.push(p);
        }
    }
    seen
}

/// A pin number in a row: digits, a ball (`A1`), or `-` for none.
fn number_cell(w: &str) -> Option<Option<String>> {
    if w == "-" || w == "–" || w == "—" {
        return Some(None);
    }
    let digits = w.trim_start_matches(|c: char| c.is_ascii_uppercase());
    let letters = w.len() - digits.len();
    (!digits.is_empty() && letters <= 2 && digits.chars().all(|c| c.is_ascii_digit())).then(|| Some(w.to_string()))
}

/// A pin name: letters, digits and `_+-/.#`, with a capital and at most
/// one small letter (`VDDIOx`, `nRST`, `1Q1`), so a heading word (`1 Pin
/// Functions`, `6 Features`) is not one.
fn pin_name_word(w: &str) -> Option<String> {
    let w = w.trim_end_matches([',', ';', ':']);
    let ok = w.len() <= 32
        && w.starts_with(|c: char| c.is_ascii_alphanumeric())
        && w.chars().all(|c| c.is_ascii_alphanumeric() || "_+-/.#".contains(c))
        && w.chars().any(|c| c.is_ascii_uppercase())
        && w.chars().filter(|c| c.is_ascii_lowercase()).count() <= 1;
    ok.then(|| w.to_string())
}

/// The pinout tables in the pages, merged by package columns; the one
/// with the most rows, or `None` when no page holds a pinout table.
///
/// A row is a line that starts with exactly one number (or `-`) per
/// package column, at least one a number, then the pin name, on the same
/// line or (with two columns or more, as ST's tables wrap) the next. A
/// pin number given two names keeps the first. Rows that name a pin by
/// device variant (ST's `18 (4) - - - PF4` beside `18 (5) - - - VSS`)
/// start with fewer cells and are left out.
pub fn read_pinout(pages: &[Page]) -> Option<Pinout> {
    let mut tables: Vec<Pinout> = Vec::new();
    for page in pages.iter().filter(|p| pinout_page(&p.text)) {
        let text = join_split_names(&page.text);
        let lines: Vec<&str> = text.lines().map(str::trim).collect();
        let mut packages = header(&lines);
        if packages.is_empty() {
            packages.push(String::new());
        }
        let k = packages.len();
        let mut rows: Vec<PinRow> = Vec::new();
        for (i, l) in lines.iter().enumerate() {
            let words: Vec<&str> = l.split_whitespace().collect();
            // A contents line (`6 Pin Configuration .... 3`) is not a row.
            if words.len() < k || l.contains("....") {
                continue;
            }
            let Some(numbers) = words[..k].iter().map(|w| number_cell(w)).collect::<Option<Vec<Option<String>>>>() else { continue };
            if numbers.iter().all(Option::is_none) {
                continue;
            }
            let name = match words.get(k) {
                Some(w) => pin_name_word(w),
                None if k >= 2 => lines[i + 1..].iter().find(|l| !l.is_empty()).and_then(|l| l.split_whitespace().next()).and_then(pin_name_word),
                None => None,
            };
            if let Some(name) = name {
                rows.push(PinRow { name, numbers });
            }
        }
        if rows.is_empty() {
            continue;
        }
        match tables.iter_mut().find(|t| t.packages == packages) {
            Some(t) => t.rows.extend(rows),
            None => tables.push(Pinout { packages, rows, page: page.page }),
        }
    }
    let mut best = tables.into_iter().max_by_key(|t| t.rows.len())?;
    // A number named twice in a column keeps its first name.
    for c in 0..best.packages.len() {
        let mut seen: BTreeMap<String, ()> = BTreeMap::new();
        for r in best.rows.iter_mut() {
            if let Some(n) = r.numbers[c].clone() {
                if seen.insert(n, ()).is_some() {
                    r.numbers[c] = None;
                }
            }
        }
    }
    Some(best)
}

fn ground_name(name: &str) -> bool {
    let u = name.to_ascii_uppercase();
    is_ground_net_name(&u) || u.starts_with("VSS") || u.starts_with("GND") || u.ends_with("GND")
}

/// How well a column fits the part, or `None` when it can't be its
/// package: one of its pin numbers has no pad, or it covers under half
/// of the part's numbered pads (a pinout given only as a drawing leaves
/// a few stray rows).
///
/// Each named pad that agrees (same pin name) scores 2, one that doesn't
/// loses 1; a supply pin on a rail, or a ground pin on ground, scores 1;
/// a supply pin on ground or a ground pin on a rail loses 2. Up to 3 more
/// for the share of the part's numbered pads the column covers.
fn column_score(board: &BoardSnapshot, fp: &Footprint, pinout: &Pinout, c: usize) -> Option<i64> {
    let rails = rail_nets(board);
    let numbered = fp.pads.iter().filter(|p| !p.pad_number.is_empty()).count();
    let mut score = 0i64;
    let mut covered = 0usize;
    for r in &pinout.rows {
        let Some(n) = &r.numbers[c] else { continue };
        let p = fp.pads.iter().find(|p| p.pad_number.eq_ignore_ascii_case(n))?;
        covered += 1;
        let board_name = pin_name(p);
        if !board_name.is_empty() {
            let (a, b) = (board_name.to_ascii_uppercase(), r.name.to_ascii_uppercase());
            score += if a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/")) || b.starts_with(&format!("{a}-")) { 2 } else { -1 };
        }
        let on_ground = p.net_id != 0 && board.net_name(p.net_id).is_some_and(is_ground_net_name);
        let on_rail = rails.contains(&p.net_id);
        if ground_name(&r.name) {
            score += if on_ground { 1 } else if on_rail { -2 } else { 0 };
        } else if is_power_pin_function(&r.name) {
            score += if on_rail { 1 } else if on_ground { -2 } else { 0 };
        }
    }
    if numbered == 0 || covered * 2 < numbered {
        return None;
    }
    Some(score + (3 * covered.min(numbered) / numbered) as i64)
}

/// The pin names for `fp` from `pinout`: the column that fits it best
/// ([`column_score`]), or `None` when none fits or the best one's pins
/// disagree with the board more than they agree.
pub fn pin_map(board: &BoardSnapshot, fp: &Footprint, pinout: &Pinout) -> Option<PinMap> {
    let (c, score) = (0..pinout.packages.len()).filter_map(|c| column_score(board, fp, pinout, c).map(|s| (c, s))).max_by_key(|(c, s)| (*s, std::cmp::Reverse(*c)))?;
    if score < 0 {
        return None;
    }
    let names: BTreeMap<String, String> =
        pinout.rows.iter().filter_map(|r| r.numbers[c].as_ref().map(|n| (n.clone(), r.name.clone()))).collect();
    let column = if pinout.packages[c].is_empty() { "the pinout table".to_string() } else { format!("the {} column of the pinout table", pinout.packages[c]) };
    Some(PinMap { from: format!("{column}, p. {}", pinout.page), names })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{LayerId, NetId, Pad, PadShape};

    fn st_pages() -> Vec<Page> {
        // STM32F030 (DS9773) Table 11 as pdf.js gives it, cut down, then
        // the LQFP48 and TSSOP20 columns filled with other pins.
        let named48 = [1, 2, 3, 5, 7, 8, 9, 23, 24, 44, 47, 48];
        let named20 = [2, 4, 5, 16, 1, 15];
        let mut fill: String = (1..=48).filter(|n| !named48.contains(n)).map(|n| format!("- {n} - - PB{n} I/O FT
")).collect();
        fill.extend((1..=20).filter(|n| !named20.contains(n)).map(|n| format!("- - - {n} PA{n} I/O FT
")));
        vec![
            Page {
                page: 28,
                text: "Table 11. STM32F030x4/6/8/C pin definitions\nPin number\nLQFP64\nLQFP48\nLQFP32\nTSSOP20\nAlternate functions Additional functions\n\
1 1 - - VDD S - - Complementary power supply\n2 2 - - PC13 I/O TC\n3 3 - -\nPC14-OSC32_IN\n(PC14)\n5 5 2 2\nPF0-OSC_IN\n7 7 4 4 NRST I/O RST -\n\
8 - - - PC0 I/O TTa\n12 8 - - VSSA S - - Analog ground\n13 9 5 5 VDDA S - - Analog power supply\n- - - VSS S -\n"
                    .into(),
            },
            Page {
                page: 30,
                text: "On LQFP32 package, PB2 is not bonded.\n31 23 16 - VSS S - - Ground\n32 24 17 16 VDD S - - Digital power supply\n\
Table 11. STM32F030x4/6/8/C pin definitions (continued)\nPin number\nLQFP64\nLQFP48\nLQFP32\nTSSOP20\n"
                    .into(),
            },
            Page { page: 31, text: format!("Table 11. pin definitions (continued)
LQFP64
LQFP48
LQFP32
TSSOP20
{fill}") },
            Page { page: 33, text: "60 44 31 1 BOOT0 I B - Boot memory selection\n63 47 32 15 V SS S - - Ground\n64 48 1 16 VDD S - - Digital power supply\nTable 11. pin definitions (continued)\nLQFP64\nLQFP48\nLQFP32\nTSSOP20\n".into() },
        ]
    }

    #[test]
    fn st_and_ti_pinout_tables_are_read() {
        let t = read_pinout(&st_pages()).unwrap();
        assert_eq!(t.packages, vec!["LQFP64", "LQFP48", "LQFP32", "TSSOP20"]);
        let row = |name: &str| t.rows.iter().find(|r| r.name == name).map(|r| r.numbers.clone());
        assert_eq!(row("VDDA").unwrap(), vec![Some("13".into()), Some("9".into()), Some("5".into()), Some("5".into())]);
        assert_eq!(row("PC14-OSC32_IN").unwrap()[1].as_deref(), Some("3"), "a name on the next line");
        assert_eq!(row("PC0").unwrap()[1], None);
        // The variant row with three cells is not a row; `V SS` is joined.
        assert_eq!(t.rows.iter().filter(|r| r.name == "VSS").count(), 2);
        assert_eq!(t.page, 28);

        let ti = vec![Page { page: 3, text: "Pin Functions\nPIN\nNO. NAME\n1 OE I Output Enable\n4 GND — Ground Pin\n7 VCC — Power Pin\n24\n48\n".into() }];
        let t = read_pinout(&ti).unwrap();
        assert_eq!(t.packages, vec![""]);
        assert_eq!(t.rows.iter().map(|r| (r.name.as_str(), r.numbers[0].as_deref().unwrap())).collect::<Vec<_>>(), vec![("OE", "1"), ("GND", "4"), ("VCC", "7")]);
        assert_eq!(read_pinout(&[Page { page: 1, text: "1 1 - - VDD S\n".into() }]), None, "no pinout heading");
        assert_eq!(read_pinout(&[Page { page: 1, text: "1 Pin Functions\n6 Pin Configuration .... 3\n".into() }]), None, "headings are not rows");
    }

    fn part(pads: usize, nets: &[(usize, NetId)], names: &[(usize, &str)]) -> (BoardSnapshot, Footprint) {
        let mut b = BoardSnapshot::default();
        b.nets.insert(1, "GND".into());
        b.nets.insert(2, "+3V3".into());
        b.nets.insert(3, "+3V3A".into());
        let pads: Vec<Pad> = (1..=pads)
            .map(|n| Pad {
                id: n as u64,
                footprint_ref: "U1".into(),
                pad_number: n.to_string(),
                net_id: nets.iter().find(|(p, _)| *p == n).map_or(0, |(_, net)| *net),
                local_position: [0.0, 0.0],
                local_rotation_deg: 0.0,
                position: [n as f64, 0.0],
                size_mm: [0.3, 1.0],
                rotation_deg: 0.0,
                shape: PadShape::Rect,
                layers: vec![LayerId::FCu],
                pin_function: names.iter().find(|(p, _)| *p == n).map_or(String::new(), |(_, s)| s.to_string()),
            })
            .collect();
        let fp = Footprint {
            reference: "U1".into(),
            kicad_uuid: None,
            value: "STM32F030C8T6".into(),
            position: [0.0, 0.0],
            rotation_deg: 0.0,
            layer: LayerId::FCu,
            pads,
            graphics: vec![],
            locked: false,
            group: None,
        };
        b.footprints.insert("U1".into(), fp.clone());
        (b, fp)
    }

    #[test]
    fn the_column_the_footprint_fits_names_its_pads() {
        let t = read_pinout(&st_pages()).unwrap();
        // An LQFP48 with no pin names: VDD 1/24/48, VSS 23/47, VDDA 9, VSSA 8.
        let nets = [(1, 2), (24, 2), (48, 2), (23, 1), (47, 1), (8, 1), (9, 3)];
        let (b, fp) = part(48, &nets, &[]);
        let m = pin_map(&b, &fp, &t).unwrap();
        assert_eq!(m.from, "the LQFP48 column of the pinout table, p. 28");
        assert_eq!((m.names["9"].as_str(), m.names["24"].as_str(), m.names["44"].as_str()), ("VDDA", "VDD", "BOOT0"));
        // A TSSOP20: LQFP64's and LQFP48's numbers run past its pads; of the
        // two that fit, the supply pins on the board pick TSSOP20.
        let (b, fp) = part(20, &[(5, 3), (16, 2), (15, 1)], &[]);
        let m = pin_map(&b, &fp, &t).unwrap();
        assert!(m.from.contains("TSSOP20"), "{}", m.from);
        assert_eq!(m.names["5"], "VDDA");
        // Supply pins on ground: no column fits.
        let (b, fp) = part(20, &[(5, 1), (16, 1), (1, 2), (15, 2)], &[]);
        assert_eq!(pin_map(&b, &fp, &t), None);
        // Pin names that agree confirm the column.
        let (b, fp) = part(48, &[], &[(1, "VDD"), (9, "VDDA"), (44, "BOOT0")]);
        assert!(pin_map(&b, &fp, &t).unwrap().from.contains("LQFP48"));
    }
}
