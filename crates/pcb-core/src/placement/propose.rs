//! Placement proposals (SPEC 14.9): which parts cost the most, and where
//! each could go instead.
//!
//! * [`part_costs`] / [`find_worst`]: each part's share of the placement
//!   score (11.4), `wire_mm + 2 mm × crossings`.
//! * [`propose`]: for each part, poses on a grid near its nets' centre and
//!   round where it is now, with its companions moved along (13.2). It
//!   keeps the best few with no placement issues (11.1) that lower the
//!   score.
//!
//! The model only ranks these against the user's goal; code finds them and
//! checks them, so a suggestion can't overlap a part or leave the board.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use super::{courtyard, follow_pose, Checker, followers, signal_nets, CompanionMap, PartPose, PlacementScore, ScoreIndex};
use crate::geometry::{dist, segments_intersect};
use crate::model::{BoardSnapshot, FpGraphic, Footprint, GraphicShape, LayerId, NetId};

/// A crossing counts as this many millimetres of wire (SPEC 11.4, 14.9).
pub const CROSSING_MM: f64 = 2.0;
/// How many parts **Find worst** takes.
pub const FIND_WORST: usize = 5;
/// Candidates kept per part.
pub const KEEP: usize = 5;
/// Suggestions published per part.
pub const PICKS: usize = 3;

/// The score as one number: lower is better.
pub fn cost(s: PlacementScore) -> f64 {
    s.wire_mm + CROSSING_MM * s.crossings as f64
}

/// Where to look.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProposeConfig {
    /// Grid spacing of the first search.
    pub step_mm: f64,
    /// Half-width of the square searched round the nets' centre.
    pub centre_radius_mm: f64,
    /// Half-width of the square searched round where the part is now: on a
    /// full board the free spots are often a short nudge away.
    pub near_radius_mm: f64,
    /// Candidates kept must be at least this far apart.
    pub min_apart_mm: f64,
}

impl Default for ProposeConfig {
    fn default() -> Self {
        Self { step_mm: 1.0, centre_radius_mm: 15.0, near_radius_mm: 6.0, min_apart_mm: 3.0 }
    }
}

/// A pose for one part, with its followers, that code has checked.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    /// `c1`, `c2`, … in order of score, best first.
    pub id: String,
    pub reference: String,
    pub pose: PartPose,
    /// Companions and group members, where they land (locked ones stay
    /// and are not listed).
    pub followers: Vec<(String, PartPose)>,
    pub score: PlacementScore,
    /// Change in wire length and crossings against the board now.
    pub delta_wire_mm: f64,
    pub delta_crossings: i64,
    /// How far the part's origin moves.
    pub moved_mm: f64,
    /// The three nearest other parts at the new pose, nearest first.
    pub near: Vec<String>,
}

impl Candidate {
    pub fn delta_cost(&self) -> f64 {
        self.delta_wire_mm + CROSSING_MM * self.delta_crossings as f64
    }

    /// `wire −12.4 mm, crossings −3`.
    pub fn delta_text(&self) -> String {
        format!("wire {} mm, crossings {}", signed(self.delta_wire_mm, 1), signed(self.delta_crossings as f64, 0))
    }
}

fn signed(v: f64, places: usize) -> String {
    let s = format!("{:.*}", places, v.abs());
    if s.trim_start_matches(['0', '.']).is_empty() {
        s
    } else if v < 0.0 {
        format!("\u{2212}{s}")
    } else {
        format!("+{s}")
    }
}

/// One part's candidates, or why it has none.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PartProposal {
    pub reference: String,
    /// The part's share of the score now, in mm (see [`part_costs`]).
    pub share_mm: f64,
    pub candidates: Vec<Candidate>,
    /// Set when there are no candidates: locked, no signal nets, or no
    /// better spot within reach.
    pub note: Option<String>,
}

/// Is this part placed by the case or the board edge, not by wiring? Edge
/// connectors and the like stay out of **Find worst**.
pub fn is_fixed_part(fp: &Footprint) -> bool {
    let prefix: String = fp.reference.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
    matches!(prefix.to_ascii_uppercase().as_str(), "J" | "CN" | "H" | "MH" | "TP" | "FID")
}

/// A footprint at another pose, its pads recomputed. A change of side
/// mirrors it as a flip does.
pub fn placed(fp: &Footprint, position: [f64; 2], rotation_deg: f64, layer: LayerId) -> Footprint {
    let mut f = fp.clone();
    let side = |l: LayerId| l == LayerId::FCu || l == LayerId::BCu;
    if side(f.layer) && side(layer) && f.layer != layer {
        f.mirror_pads_to_other_side();
    }
    f.position = position;
    f.rotation_deg = rotation_deg;
    f.layer = layer;
    f.recompute_pads();
    f
}

/// `fp` with its drawings replaced by one courtyard line across the box
/// [`courtyard`] finds, so trying a pose clones little and finds the same
/// courtyard.
fn slim(fp: &Footprint) -> Footprint {
    let mut at_origin = fp.clone();
    at_origin.position = [0.0, 0.0];
    at_origin.rotation_deg = 0.0;
    let q = courtyard(&at_origin);
    let layer = if fp.layer == LayerId::BCu { "B.CrtYd" } else { "F.CrtYd" };
    let mut f = fp.clone();
    f.graphics = LayerId::from_kicad_name(layer)
        .map(|layer| FpGraphic { layer, shape: GraphicShape::Line { start: q[0], end: q[2] }, width_mm: 0.05, filled: false })
        .into_iter()
        .collect();
    f
}

/// Each part's share of `wire_mm + 2 mm × crossings`, largest first: a
/// tree edge's length is split between the parts at its two ends, and a
/// crossing's 2 mm between the parts at its four ends.
pub fn part_costs(board: &BoardSnapshot) -> Vec<(String, f64)> {
    let nets: BTreeSet<NetId> = signal_nets(board).into_keys().collect();
    let mut pts: BTreeMap<NetId, Vec<([f64; 2], &str)>> = BTreeMap::new();
    for f in board.footprints.values() {
        for p in &f.pads {
            if nets.contains(&p.net_id) {
                pts.entry(p.net_id).or_default().push((p.position, f.reference.as_str()));
            }
        }
    }
    struct E<'a> {
        net: NetId,
        a: [f64; 2],
        b: [f64; 2],
        ra: &'a str,
        rb: &'a str,
    }
    let mut edges: Vec<E> = Vec::new();
    for (net, p) in &pts {
        let xy: Vec<[f64; 2]> = p.iter().map(|(q, _)| *q).collect();
        for (i, j) in super::mst_pairs(&xy) {
            edges.push(E { net: *net, a: p[i].0, b: p[j].0, ra: p[i].1, rb: p[j].1 });
        }
    }
    let mut share: BTreeMap<&str, f64> = BTreeMap::new();
    for e in &edges {
        let l = dist(e.a, e.b) / 2.0;
        *share.entry(e.ra).or_default() += l;
        *share.entry(e.rb).or_default() += l;
    }
    const CELL: f64 = 5.0;
    let mut grid: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
    let cells = |e: &E| {
        let c = |v: f64| (v / CELL).floor() as i32;
        let (x0, x1) = (c(e.a[0].min(e.b[0])), c(e.a[0].max(e.b[0])));
        let (y0, y1) = (c(e.a[1].min(e.b[1])), c(e.a[1].max(e.b[1])));
        (x0..=x1).flat_map(move |x| (y0..=y1).map(move |y| (x, y)))
    };
    for (i, e) in edges.iter().enumerate() {
        for c in cells(e) {
            grid.entry(c).or_default().push(i);
        }
    }
    let mut seen = vec![usize::MAX; edges.len()];
    for (i, e) in edges.iter().enumerate() {
        for c in cells(e) {
            for &j in grid.get(&c).into_iter().flatten() {
                if j <= i || seen[j] == i {
                    continue;
                }
                seen[j] = i;
                let f = &edges[j];
                if e.net != f.net && segments_intersect(e.a, e.b, f.a, f.b) {
                    for r in [e.ra, e.rb, f.ra, f.rb] {
                        *share.entry(r).or_default() += CROSSING_MM / 4.0;
                    }
                }
            }
        }
    }
    let mut out: Vec<(String, f64)> = share.into_iter().map(|(r, s)| (r.to_string(), s)).collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

/// The `n` parts with the largest share that a viewer move could change:
/// not locked, not a companion (it moves with its owner), not an edge
/// connector or mounting hole.
pub fn find_worst(board: &BoardSnapshot, map: &CompanionMap, n: usize) -> Vec<String> {
    part_costs(board)
        .into_iter()
        .filter(|(r, _)| {
            board.footprints.get(r).is_some_and(|f| !f.locked && !is_fixed_part(f)) && !map.owner_of.contains_key(r)
        })
        .take(n)
        .map(|(r, _)| r)
        .collect()
}

/// What the viewer asks for: proposals for `refs`, or for **Find worst**'s
/// parts when `refs` is `None`. With `with_companions` false (the toolbar's
/// Move companions off) parts move alone.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProposeRequest {
    pub refs: Option<Vec<String>>,
    pub decoupling: super::DecouplingConfig,
    pub with_companions: bool,
    #[serde(default)]
    pub config: ProposeConfig,
}

/// Run a [`ProposeRequest`] (on the task worker, SPEC 9.6).
pub fn run(board: &BoardSnapshot, req: &ProposeRequest) -> Vec<PartProposal> {
    let map = super::companions(board, &req.decoupling);
    let refs = req.refs.clone().unwrap_or_else(|| find_worst(board, &map, FIND_WORST));
    let moving = if req.with_companions { map } else { CompanionMap::default() };
    propose(board, &moving, &req.config, &refs)
}

/// The centre of the pads that share a signal net with `fp`, on other parts.
fn net_centre(board: &BoardSnapshot, fp: &Footprint, skip: &BTreeSet<String>) -> Option<[f64; 2]> {
    let nets: BTreeSet<NetId> = signal_nets(board).into_keys().collect();
    let mine: BTreeSet<NetId> = fp.pads.iter().map(|p| p.net_id).filter(|n| nets.contains(n)).collect();
    let (mut sx, mut sy, mut n) = (0.0, 0.0, 0usize);
    for f in board.footprints.values().filter(|f| !skip.contains(&f.reference)) {
        for p in f.pads.iter().filter(|p| mine.contains(&p.net_id)) {
            sx += p.position[0];
            sy += p.position[1];
            n += 1;
        }
    }
    (n > 0).then(|| [sx / n as f64, sy / n as f64])
}

fn square(centre: [f64; 2], radius: f64, step: f64) -> impl Iterator<Item = [f64; 2]> {
    let k = (radius / step).round() as i32;
    let snap = |v: f64| (v / step).round() * step;
    let c = [snap(centre[0]), snap(centre[1])];
    (-k..=k).flat_map(move |i| (-k..=k).map(move |j| [c[0] + i as f64 * step, c[1] + j as f64 * step]))
}

struct Tried {
    pose: PartPose,
    followers: Vec<(String, PartPose)>,
    score: PlacementScore,
}

/// Candidates for each of `refs` (SPEC 14.9), best first, at most [`KEEP`]
/// each. `map` is the board's companion map (13.1).
pub fn propose(board: &BoardSnapshot, map: &CompanionMap, cfg: &ProposeConfig, refs: &[String]) -> Vec<PartProposal> {
    let ix = ScoreIndex::build(board);
    let checker = Checker::new(board);
    let shares: BTreeMap<String, f64> = part_costs(board).into_iter().collect();
    refs.iter().map(|r| propose_one(board, map, cfg, &ix, &checker, shares.get(r).copied().unwrap_or(0.0), r)).collect()
}

fn propose_one(
    board: &BoardSnapshot,
    map: &CompanionMap,
    cfg: &ProposeConfig,
    ix: &ScoreIndex,
    checker: &Checker,
    share_mm: f64,
    r: &str,
) -> PartProposal {
    let none = |note: &str| PartProposal { reference: r.to_string(), share_mm, candidates: Vec::new(), note: Some(note.to_string()) };
    let Some(fp) = board.footprints.get(r) else { return none("not on the board") };
    if fp.locked {
        return none("locked");
    }
    let refs = BTreeSet::from([r.to_string()]);
    let follow: Vec<Footprint> =
        followers(board, map, &refs).iter().filter_map(|f| board.footprints.get(f)).filter(|f| !f.locked).map(slim).collect();
    let mut group: BTreeSet<String> = follow.iter().map(|f| f.reference.clone()).collect();
    group.insert(r.to_string());
    let Some(centre) = net_centre(board, fp, &group) else { return none("no signal nets to other parts") };

    let now = cost(ix.score);
    let from = PartPose::of(fp);
    let sides: Vec<LayerId> = if follow.is_empty() && matches!(fp.layer, LayerId::FCu | LayerId::BCu) {
        vec![fp.layer, fp.layer.flip_side()]
    } else {
        vec![fp.layer]
    };
    let lean = slim(fp);
    let mut start = vec![lean.clone()];
    start.extend(follow.iter().cloned());
    let before = ix.prepare(&start);
    let try_pose = |pose: PartPose| -> Option<Tried> {
        let main = placed(&lean, pose.position, pose.rotation_deg, pose.layer);
        if !checker.check(&main, &group).is_empty() {
            return None;
        }
        let mut moved = vec![main];
        let mut fl = Vec::new();
        for f in &follow {
            let p = follow_pose(from, pose, PartPose::of(f));
            let g = placed(f, p.position, p.rotation_deg, p.layer);
            if !checker.check(&g, &group).is_empty() {
                return None;
            }
            fl.push((f.reference.clone(), p));
            moved.push(g);
        }
        let score = before.score(&moved);
        (cost(score) < now - 1e-6).then_some(Tried { pose, followers: fl, score })
    };

    // A coarse grid first, then finer round the best (below).
    let coarse = cfg.step_mm * 2.0;
    let mut spots: Vec<[f64; 2]> = square(centre, cfg.centre_radius_mm, coarse).collect();
    spots.extend(square(fp.position, cfg.near_radius_mm, coarse));
    let mut seen: BTreeSet<(i64, i64)> = BTreeSet::new();
    spots.retain(|p| seen.insert(((p[0] * 1000.0).round() as i64, (p[1] * 1000.0).round() as i64)));
    let mut found: Vec<Tried> = Vec::new();
    for &layer in &sides {
        for rot in [0.0, 90.0, 180.0, 270.0] {
            for &p in &spots {
                found.extend(try_pose(PartPose { position: p, rotation_deg: rot, layer }));
            }
        }
    }
    // Refine round the best few: the step, then half of it.
    for h in [cfg.step_mm, cfg.step_mm / 2.0] {
        found.sort_by(|a, b| cost(a.score).total_cmp(&cost(b.score)));
        let seeds: Vec<PartPose> = found.iter().take(KEEP * 3).map(|t| t.pose).collect();
        let mut tried: BTreeSet<(i64, i64, i64, LayerId)> = BTreeSet::new();
        for s in seeds {
            for dx in [-h, 0.0, h] {
                for dy in [-h, 0.0, h] {
                    let p = [s.position[0] + dx, s.position[1] + dy];
                    let key = ((p[0] * 1000.0).round() as i64, (p[1] * 1000.0).round() as i64, s.rotation_deg as i64, s.layer);
                    if (dx != 0.0 || dy != 0.0) && tried.insert(key) {
                        found.extend(try_pose(PartPose { position: p, ..s }));
                    }
                }
            }
        }
    }
    found.sort_by(|a, b| cost(a.score).total_cmp(&cost(b.score)).then_with(|| dist(a.pose.position, from.position).total_cmp(&dist(b.pose.position, from.position))));

    // The best by score, but with room for a goal to choose: the best on
    // the part's own side, the best without a turn, and the shortest move
    // are kept too when they lower the score.
    let unturned = |t: &Tried| {
        let d = (t.pose.rotation_deg - from.rotation_deg).rem_euclid(360.0);
        t.pose.layer == from.layer && !(0.5..=359.5).contains(&d)
    };
    let mut order: Vec<usize> = Vec::new();
    order.extend(found.iter().position(|_| true));
    order.extend(found.iter().position(|t| t.pose.layer == from.layer));
    order.extend(found.iter().position(unturned));
    order.extend((0..found.len()).min_by(|a, b| dist(found[*a].pose.position, from.position).total_cmp(&dist(found[*b].pose.position, from.position))));
    order.extend(0..found.len());
    let mut picked: Vec<usize> = Vec::new();
    for i in order {
        if picked.len() >= KEEP {
            break;
        }
        let t = &found[i];
        if picked.iter().all(|k| *k != i && dist(found[*k].pose.position, t.pose.position) >= cfg.min_apart_mm) {
            picked.push(i);
        }
    }
    picked.sort_unstable();
    if picked.is_empty() {
        return none("no free spot within reach lowers the score");
    }
    let mut slots: Vec<Option<Tried>> = found.into_iter().map(Some).collect();
    let kept: Vec<Tried> = picked.into_iter().filter_map(|i| slots[i].take()).collect();
    let candidates = kept
        .into_iter()
        .enumerate()
        .map(|(i, t)| {
            let skip: BTreeSet<&str> = group.iter().map(String::as_str).collect();
            let mut near: Vec<(&str, f64)> = board
                .footprints
                .values()
                .filter(|f| !skip.contains(f.reference.as_str()))
                .map(|f| (f.reference.as_str(), dist(f.position, t.pose.position)))
                .collect();
            near.sort_by(|a, b| a.1.total_cmp(&b.1));
            Candidate {
                id: format!("c{}", i + 1),
                reference: r.to_string(),
                pose: t.pose,
                followers: t.followers,
                score: t.score,
                delta_wire_mm: t.score.wire_mm - ix.score.wire_mm,
                delta_crossings: t.score.crossings as i64 - ix.score.crossings as i64,
                moved_mm: dist(t.pose.position, from.position),
                near: near.into_iter().take(3).map(|(r, _)| r.to_string()).collect(),
            }
        })
        .collect();
    PartProposal { reference: r.to_string(), share_mm, candidates, note: None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::placement::{check_placement, companions, DecouplingConfig};

    #[test]
    fn signed_text() {
        assert_eq!(signed(-12.44, 1), "\u{2212}12.4");
        assert_eq!(signed(3.0, 0), "+3");
        assert_eq!(signed(0.0, 0), "0");
        assert_eq!(signed(-0.01, 1), "0.0");
    }

    #[test]
    fn demo_board_proposals_lower_the_score_and_are_clear() {
        let board = crate::demo::DemoBoardGenerator::new().board();
        let map = companions(&board, &DecouplingConfig::default());
        let costs = part_costs(&board);
        let total: f64 = costs.iter().map(|(_, c)| c).sum();
        assert!((total - cost(ScoreIndex::build(&board).score)).abs() < 1e-6, "shares add up to the score");
        let worst = find_worst(&board, &map, FIND_WORST);
        assert!(!worst.is_empty() && worst.len() <= FIND_WORST);
        let props = propose(&board, &map, &ProposeConfig::default(), &worst);
        let ix = ScoreIndex::build(&board);
        let mut any = false;
        for p in &props {
            for c in &p.candidates {
                any = true;
                assert!(cost(c.score) < cost(ix.score));
                let fp = &board.footprints[&c.reference];
                let mut moved = vec![placed(fp, c.pose.position, c.pose.rotation_deg, c.pose.layer)];
                for (r, q) in &c.followers {
                    moved.push(placed(&board.footprints[r], q.position, q.rotation_deg, q.layer));
                }
                let group: BTreeSet<String> = moved.iter().map(|f| f.reference.clone()).collect();
                for m in &moved {
                    assert!(check_placement(&board, m, &group).is_empty(), "{} at {:?}", m.reference, m.position);
                }
                assert_eq!(ix.with_moved(&board, &moved), c.score);
            }
        }
        assert!(any, "the demo board has somewhere better for at least one part");
    }
}
