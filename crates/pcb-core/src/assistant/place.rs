//! Placement proposals' goal step (SPEC 14.9).
//!
//! Code finds and checks each part's candidates
//! ([`crate::placement::propose`]). The model reads the user's goal once
//! and says which kind of spot it asks for ([`Goal`]); code then ranks every
//! part's candidates by that, and writes the reasons from the numbers.
//!
//! Asked to rank the candidates itself, the default model put the goal's
//! spot first no more often than ranking by score alone (2 of 10 on the
//! eval suite), and its reasons were sometimes wrong. Reading a goal's
//! intent is the part it does well, as for Ask the board (14.8).

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::ChatMessage;
use crate::geometry::dist;
use crate::model::{BoardSnapshot, LayerId};
use crate::placement::propose::{Candidate, PartProposal, PICKS};

/// What a goal asks for, in a form code can rank by.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Goal {
    /// Close to this part.
    Near { part: String },
    /// On this side: `top` or `bottom`.
    Side { side: String },
    /// Same side and rotation as now.
    NoTurn,
    /// As short a move as can be.
    ShortMove,
    /// The biggest drop in the score; also an empty goal.
    Score,
}

/// The kinds the model may name, with what each means.
pub const GOAL_KINDS: &[(&str, &str)] = &[
    ("score", "the shortest, least crossed wiring; also when the goal asks for nothing else"),
    ("near", "close to another part the goal names"),
    ("top_side", "on the top side"),
    ("bottom_side", "on the bottom side"),
    ("no_turn", "keep its rotation and side; no turning or flipping"),
    ("short_move", "move it as little as possible; a small nudge"),
];

/// Parts the goal names: a reference, or a word that only one part's
/// value contains (three letters or more, not a plain lower-case word). In
/// the goal's order, no repeats.
pub fn goal_parts(board: &BoardSnapshot, goal: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for w in goal.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-')).filter(|w| !w.is_empty()) {
        let hit = board.footprints.keys().find(|r| r.eq_ignore_ascii_case(w)).cloned().or_else(|| {
            if w.len() < 3 || w.chars().all(|c| c.is_ascii_lowercase()) {
                return None;
            }
            let lw = w.to_ascii_lowercase();
            let hits: Vec<&String> =
                board.footprints.values().filter(|f| f.value.to_ascii_lowercase().contains(&lw)).map(|f| &f.reference).collect();
            (hits.len() == 1).then(|| hits[0].clone())
        });
        if let Some(r) = hit {
            if !out.contains(&r) {
                out.push(r);
            }
        }
    }
    out
}

/// `{"kind": …}`, one of [`GOAL_KINDS`].
pub fn goal_schema() -> Value {
    let kinds: Vec<&str> = GOAL_KINDS.iter().map(|(k, _)| *k).collect();
    json!({
        "type": "object",
        "properties": { "kind": { "type": "string", "enum": kinds } },
        "required": ["kind"]
    })
}

const SYSTEM: &str = "You help someone place parts on a printed circuit board. \
Code finds and checks the new spots; you only say what kind of spot the person's goal asks for.";

/// The goal prompt: what kind of spot does it ask for? `parts` are the
/// parts being placed.
pub fn goal_messages(goal: &str, parts: &[String]) -> Vec<ChatMessage> {
    let kinds: Vec<String> = GOAL_KINDS.iter().map(|(k, d)| format!("- {k}: {d}")).collect();
    let user = format!(
        "Parts being placed: {}
The goal: \"{}\"

Kinds of spot:
{}

Which kind does the goal ask for? Answer as {{\"kind\": \"...\"}}.",
        parts.join(", "),
        goal.trim(),
        kinds.join("\n")
    );
    vec![ChatMessage::system(SYSTEM), ChatMessage::user(user)]
}

/// The goal as code ranks it. `near` takes the first part the goal names
/// that isn't being placed; with none, or an unknown kind, it's `score`.
/// `None` if the reply isn't the expected JSON.
pub fn read_goal(json: &str, board: &BoardSnapshot, goal: &str, placing: &[String]) -> Option<Goal> {
    let v: Value = serde_json::from_str(json.trim()).ok()?;
    let kind = v.get("kind")?.as_str()?;
    Some(match kind {
        "near" => goal_parts(board, goal)
            .into_iter()
            .find(|r| !placing.contains(r))
            .map_or(Goal::Score, |part| Goal::Near { part }),
        "top_side" => Goal::Side { side: "top".into() },
        "bottom_side" => Goal::Side { side: "bottom".into() },
        "no_turn" => Goal::NoTurn,
        "short_move" => Goal::ShortMove,
        _ => Goal::Score,
    })
}

fn unturned(board: &BoardSnapshot, c: &Candidate) -> bool {
    board.footprints.get(&c.reference).is_some_and(|f| {
        let d = (c.pose.rotation_deg - f.rotation_deg).rem_euclid(360.0);
        c.pose.layer == f.layer && !(0.5..=359.5).contains(&d)
    })
}

fn want_side(side: &str) -> LayerId {
    if side.eq_ignore_ascii_case("bottom") {
        LayerId::BCu
    } else {
        LayerId::FCu
    }
}

/// How well a candidate meets the goal: lower is better. Ties go to the
/// score.
fn goal_key(board: &BoardSnapshot, c: &Candidate, goal: &Goal) -> f64 {
    match goal {
        Goal::Near { part } => board.footprints.get(part).map_or(0.0, |o| dist(c.pose.position, o.position)),
        Goal::Side { side } => f64::from(c.pose.layer != want_side(side)),
        Goal::NoTurn => f64::from(!unturned(board, c)),
        Goal::ShortMove => c.moved_mm,
        Goal::Score => c.delta_cost(),
    }
}

/// The candidates that meet the goal best: within 1 mm of the closest or
/// shortest, the right side or rotation, or within 2 % of the best score.
/// The eval suite's answer key (14.10).
pub fn best_for_goal(board: &BoardSnapshot, p: &PartProposal, goal: &Goal) -> Vec<String> {
    let keys: Vec<f64> = p.candidates.iter().map(|c| goal_key(board, c, goal)).collect();
    let min = keys.iter().copied().fold(f64::INFINITY, f64::min);
    let tol = match goal {
        Goal::Near { .. } | Goal::ShortMove => 1.0,
        Goal::Side { .. } | Goal::NoTurn => {
            if min > 0.5 {
                return Vec::new();
            }
            0.0
        }
        Goal::Score => 0.02 * min.abs(),
    };
    p.candidates.iter().zip(keys).filter(|(_, k)| *k <= min + tol + 1e-9).map(|(c, _)| c.id.clone()).collect()
}

/// Why a candidate was picked, from the numbers.
pub fn reason(board: &BoardSnapshot, c: &Candidate, goal: &Goal) -> String {
    let head = match goal {
        Goal::Near { part } => match board.footprints.get(part) {
            Some(o) => format!("{:.1} mm from {part}", dist(c.pose.position, o.position)),
            None => "Shorter wiring".to_string(),
        },
        Goal::Side { side } if c.pose.layer == want_side(side) => format!("On the {} side", side.to_ascii_lowercase()),
        Goal::Side { side } => format!("Not on the {} side (no spot there was better)", side.to_ascii_lowercase()),
        Goal::NoTurn if unturned(board, c) => "Same rotation and side".to_string(),
        Goal::NoTurn => "Turned or flipped (no unturned spot was better)".to_string(),
        Goal::ShortMove => format!("A {:.1} mm move", c.moved_mm),
        Goal::Score => "Shorter, less crossed wiring".to_string(),
    };
    let mut s = format!("{head}: {}", c.delta_text());
    if !c.followers.is_empty() {
        s.push_str(&format!(", with its {} companion(s)", c.followers.len()));
    }
    s.push('.');
    s
}

/// The best [`PICKS`] candidates for the goal, best first, each with its
/// reason.
pub fn rank(board: &BoardSnapshot, p: &PartProposal, goal: &Goal) -> Vec<(String, String)> {
    let mut cs: Vec<&Candidate> = p.candidates.iter().collect();
    cs.sort_by(|a, b| goal_key(board, a, goal).total_cmp(&goal_key(board, b, goal)).then(a.delta_cost().total_cmp(&b.delta_cost())));
    cs.into_iter().take(PICKS).map(|c| (c.id.clone(), reason(board, c, goal))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::placement::propose::{find_worst, propose, ProposeConfig, FIND_WORST};
    use crate::placement::{companions, DecouplingConfig};

    fn demo() -> (BoardSnapshot, Vec<PartProposal>) {
        let board = crate::demo::DemoBoardGenerator::new().board();
        let map = companions(&board, &DecouplingConfig::default());
        let worst = find_worst(&board, &map, FIND_WORST);
        let props = propose(&board, &map, &ProposeConfig::default(), &worst);
        (board, props)
    }

    #[test]
    fn goals_are_read_and_ranked_by_code() {
        let (board, props) = demo();
        let p = props.iter().find(|p| p.candidates.len() >= 2).expect("a part with candidates");
        let other = board.footprints.keys().find(|r| **r != p.reference).unwrap().clone();
        let goal = format!("keep it near {other}");
        let placing = vec![p.reference.clone()];
        assert_eq!(read_goal(r#"{"kind":"near"}"#, &board, &goal, &placing), Some(Goal::Near { part: other.clone() }));
        assert_eq!(read_goal(r#"{"kind":"near"}"#, &board, "near the edge", &placing), Some(Goal::Score));
        assert_eq!(read_goal(r#"{"kind":"top_side"}"#, &board, "", &placing), Some(Goal::Side { side: "top".into() }));
        assert_eq!(read_goal(r#"{"kind":"whatever"}"#, &board, "", &placing), Some(Goal::Score));
        assert!(read_goal("nope", &board, "", &placing).is_none());

        for g in [Goal::Near { part: other.clone() }, Goal::ShortMove, Goal::Score] {
            let picks = rank(&board, p, &g);
            assert!(!picks.is_empty() && picks.len() <= PICKS);
            assert!(best_for_goal(&board, p, &g).contains(&picks[0].0), "{g:?}: code's first pick meets the goal");
        }
        let near = rank(&board, p, &Goal::Near { part: other.clone() });
        assert!(near[0].1.contains(&other), "{}", near[0].1);
        assert!(rank(&board, p, &Goal::Score)[0].1.starts_with("Shorter"));
        let m = goal_messages(&goal, &placing);
        assert!(m[1].content.contains(&goal) && m[1].content.contains("short_move"));
        assert_eq!(goal_schema()["properties"]["kind"]["enum"].as_array().unwrap().len(), GOAL_KINDS.len());
    }

    #[test]
    fn goal_names_parts() {
        let (board, _) = demo();
        let r = board.footprints.keys().next().unwrap().clone();
        assert_eq!(goal_parts(&board, &format!("move it near {}", r.to_lowercase())), vec![r]);
        assert!(goal_parts(&board, "move it near the top").is_empty());
    }
}
