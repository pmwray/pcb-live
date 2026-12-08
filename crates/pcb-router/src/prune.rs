//! A net's copper as connected groups, and pruning what a move broke
//! (SPEC 11.8).

use std::collections::{BTreeSet, VecDeque};

use pcb_core::ratsnest::{copper_connected, end_touches, CopperRef};
use pcb_core::geometry::{dist, point_segment_distance};
use pcb_core::{BoardSnapshot, ItemId, NetId, Pad, TrackSegment, Via};

/// One net's pads and copper.
pub struct NetCopper<'a> {
    pub pads: Vec<&'a Pad>,
    pub segs: Vec<&'a TrackSegment>,
    pub vias: Vec<&'a Via>,
}

impl<'a> NetCopper<'a> {
    pub fn of(board: &'a BoardSnapshot, net: NetId) -> Self {
        NetCopper {
            pads: board.footprints.values().flat_map(|f| &f.pads).filter(|p| p.net_id == net).collect(),
            segs: board.segments.values().filter(|s| s.net_id == net).collect(),
            vias: board.vias.values().filter(|v| v.net_id == net).collect(),
        }
    }

    fn len(&self) -> usize {
        self.pads.len() + self.segs.len() + self.vias.len()
    }

    /// Node `i`: pads first, then segments, then vias.
    fn node(&self, i: usize) -> Node<'a> {
        let (p, s) = (self.pads.len(), self.segs.len());
        if i < p {
            CopperRef::Pad(self.pads[i])
        } else if i < p + s {
            CopperRef::Seg(self.segs[i - p])
        } else {
            CopperRef::Via(self.vias[i - p - s])
        }
    }

    /// The group (smallest node index of its connected set) of each node.
    pub fn groups(&self) -> Vec<usize> {
        let n = self.len();
        let mut parent: Vec<usize> = (0..n).collect();
        fn find(p: &mut [usize], i: usize) -> usize {
            let mut r = i;
            while p[r] != r {
                r = p[r];
            }
            let mut i = i;
            while p[i] != r {
                let next = p[i];
                p[i] = r;
                i = next;
            }
            r
        }
        for i in 0..n {
            for j in i + 1..n {
                if touches(self.node(i), self.node(j)) {
                    let (a, b) = (find(&mut parent, i), find(&mut parent, j));
                    if a != b {
                        parent[a.max(b)] = a.min(b);
                    }
                }
            }
        }
        (0..n).map(|i| find(&mut parent, i)).collect()
    }

    /// Group of each pad, segment and via, split by kind.
    pub fn split_groups(&self) -> (Vec<usize>, Vec<usize>, Vec<usize>) {
        let g = self.groups();
        let (p, s) = (self.pads.len(), self.segs.len());
        (g[..p].to_vec(), g[p..p + s].to_vec(), g[p + s..].to_vec())
    }
}

type Node<'a> = CopperRef<'a>;

fn touches(a: Node, b: Node) -> bool {
    copper_connected(a, b)
}

/// Whether end `e` of `s` meets `x`, so it is not a dead end there.
///
/// Router tracks are chains of grid steps shorter than the track width, so
/// the free end of a step lies within the copper of the step after it. When
/// both ends of `s` touch `x`, `x` only holds the end `e` up if `e` is well
/// inside it: on a track's centre line, near a via's centre, or in a pad.
fn end_meets(s: &TrackSegment, e: [f64; 2], x: Node) -> bool {
    if !end_touches(e, s.width_mm, s.layer, x) {
        return false;
    }
    let other = if e == s.start { s.end } else { s.start };
    if !end_touches(other, s.width_mm, s.layer, x) {
        return true;
    }
    match x {
        CopperRef::Seg(t) => point_segment_distance(e, t.start, t.end) <= t.width_mm / 4.0,
        CopperRef::Via(v) => dist(e, v.position) <= v.diameter_mm / 4.0,
        CopperRef::Pad(_) => end_touches(e, 0.0, s.layer, x),
    }
}

/// Whether segment end `e` of `s` touches any other copper or pad of the
/// net.
fn end_attached(c: &NetCopper, s: &TrackSegment, e: [f64; 2]) -> bool {
    c.pads.iter().any(|p| end_meets(s, e, Node::Pad(p)))
        || c.vias.iter().any(|v| end_meets(s, e, Node::Via(v)))
        || c.segs.iter().any(|t| t.id != s.id && end_meets(s, e, Node::Seg(t)))
}

/// What to remove from `net`'s copper so the rest is worth keeping:
/// unlocked items in `bad` (DRC), unlocked items in groups with no pad,
/// and unlocked dead ends, repeatedly. Returns (segments, vias).
pub fn prune(board: &BoardSnapshot, net: NetId, bad: &BTreeSet<ItemId>) -> (Vec<ItemId>, Vec<ItemId>) {
    let mut work = board.clone();
    work.segments.retain(|_, s| s.net_id == net);
    work.vias.retain(|_, v| v.net_id == net);
    let mut removed_s = Vec::new();
    let mut removed_v = Vec::new();
    let drop = |w: &mut BoardSnapshot, segs: Vec<ItemId>, vias: Vec<ItemId>, rs: &mut Vec<ItemId>, rv: &mut Vec<ItemId>| {
        for id in segs {
            if w.segments.remove(&id).is_some() {
                rs.push(id);
            }
        }
        for id in vias {
            if w.vias.remove(&id).is_some() {
                rv.push(id);
            }
        }
    };
    let s0: Vec<ItemId> = work.segments.values().filter(|s| !s.locked && bad.contains(&s.id)).map(|s| s.id).collect();
    let v0: Vec<ItemId> = work.vias.values().filter(|v| !v.locked && bad.contains(&v.id)).map(|v| v.id).collect();
    drop(&mut work, s0, v0, &mut removed_s, &mut removed_v);
    loop {
        let (segs, vias) = {
            let c = NetCopper::of(&work, net);
            let (pg, sg, vg) = c.split_groups();
            let with_pad: BTreeSet<usize> = pg.into_iter().collect();
            let mut segs: Vec<ItemId> = c
                .segs
                .iter()
                .zip(&sg)
                .filter(|(s, g)| !s.locked && (!with_pad.contains(g) || !end_attached(&c, s, s.start) || !end_attached(&c, s, s.end)))
                .map(|(s, _)| s.id)
                .collect();
            let vias: Vec<ItemId> = c
                .vias
                .iter()
                .zip(&vg)
                .filter(|(v, g)| {
                    let links = c.segs.iter().filter(|s| touches(Node::Via(v), Node::Seg(s))).count()
                        + c.pads.iter().filter(|p| touches(Node::Via(v), Node::Pad(p))).count();
                    !v.locked && (!with_pad.contains(g) || links <= 1)
                })
                .map(|(v, _)| v.id)
                .collect();
            segs.sort_unstable();
            (segs, vias)
        };
        if segs.is_empty() && vias.is_empty() {
            break;
        }
        drop(&mut work, segs, vias, &mut removed_s, &mut removed_v);
    }
    (removed_s, removed_v)
}

/// What to clear from `net`'s copper after its pads in `vacated` moved
/// away: starting at the copper that touched them, unlocked tracks with an
/// end that now meets nothing of the net, and unlocked vias left with no
/// track or pad, repeatedly. Copper reached that still leads somewhere
/// stays, and so does everything never reached (stitching vias, other
/// pads' fan-outs). Returns (segments, vias).
pub fn prune_vacated(board: &BoardSnapshot, net: NetId, vacated: &[&Pad]) -> (Vec<ItemId>, Vec<ItemId>) {
    let c = NetCopper::of(board, net);
    let (ns, nv) = (c.segs.len(), c.vias.len());
    let mut seg_gone = vec![false; ns];
    let mut via_gone = vec![false; nv];
    // Work items: segment k, or via ns + k.
    let mut queue: VecDeque<usize> = VecDeque::new();
    for old in vacated {
        for (k, s) in c.segs.iter().enumerate() {
            if touches(Node::Pad(old), Node::Seg(s)) {
                queue.push_back(k);
            }
        }
        for (k, v) in c.vias.iter().enumerate() {
            if touches(Node::Pad(old), Node::Via(v)) {
                queue.push_back(ns + k);
            }
        }
    }
    let end_live = |s: &TrackSegment, e: [f64; 2], seg_gone: &[bool], via_gone: &[bool]| {
        c.pads.iter().any(|p| end_meets(s, e, Node::Pad(p)))
            || c.vias.iter().zip(via_gone).any(|(v, g)| !g && end_meets(s, e, Node::Via(v)))
            || c.segs.iter().zip(seg_gone).any(|(t, g)| !g && t.id != s.id && end_meets(s, e, Node::Seg(t)))
    };
    while let Some(i) = queue.pop_front() {
        let removed = if i < ns {
            let s = c.segs[i];
            let dead = !seg_gone[i]
                && !s.locked
                && (!end_live(s, s.start, &seg_gone, &via_gone) || !end_live(s, s.end, &seg_gone, &via_gone));
            if dead {
                seg_gone[i] = true;
            }
            dead.then_some(Node::Seg(s))
        } else {
            let v = c.vias[i - ns];
            let linked = c.pads.iter().any(|p| touches(Node::Via(v), Node::Pad(p)))
                || c.segs.iter().zip(&seg_gone).any(|(s, g)| !g && touches(Node::Via(v), Node::Seg(s)));
            let dead = !via_gone[i - ns] && !v.locked && !linked;
            if dead {
                via_gone[i - ns] = true;
            }
            dead.then_some(Node::Via(v))
        };
        // What touched a removed item may be a dead end now.
        if let Some(r) = removed {
            for (k, s) in c.segs.iter().enumerate() {
                if !seg_gone[k] && touches(r, Node::Seg(s)) {
                    queue.push_back(k);
                }
            }
            for (k, v) in c.vias.iter().enumerate() {
                if !via_gone[k] && touches(r, Node::Via(v)) {
                    queue.push_back(ns + k);
                }
            }
        }
    }
    let segs = c.segs.iter().zip(&seg_gone).filter(|(_, g)| **g).map(|(s, _)| s.id).collect();
    let vias = c.vias.iter().zip(&via_gone).filter(|(_, g)| **g).map(|(v, _)| v.id).collect();
    (segs, vias)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pcb_core::ids::fnv1a64;
    use pcb_core::{BoardSnapshot, Footprint, LayerId, PadShape};

    fn pad(r: &str, net: NetId, at: [f64; 2]) -> Footprint {
        let mut f = Footprint {
            reference: r.into(),
            kicad_uuid: None,
            value: String::new(),
            position: at,
            rotation_deg: 0.0,
            layer: LayerId::FCu,
            pads: vec![Pad {
                id: fnv1a64(r),
                footprint_ref: r.into(),
                pad_number: "1".into(),
                net_id: net,
                local_position: [0.0, 0.0],
                local_rotation_deg: 0.0,
                position: at,
                size_mm: [1.0, 1.0],
                rotation_deg: 0.0,
                shape: PadShape::Rect,
                layers: vec![LayerId::FCu],
                pin_function: String::new(),
            }],
            graphics: vec![],
            locked: false,
            group: None,
        };
        f.recompute_pads();
        f
    }

    fn seg(id: &str, a: [f64; 2], b: [f64; 2], locked: bool) -> TrackSegment {
        TrackSegment { id: fnv1a64(id), kicad_uuid: None, net_id: 1, layer: LayerId::FCu, start: a, end: b, width_mm: 0.2, locked }
    }

    /// Two pads joined by a two-piece track, plus a stub and a floating
    /// piece.
    fn board() -> BoardSnapshot {
        let mut b = BoardSnapshot::default();
        b.nets.insert(1, "SIG".into());
        for f in [pad("A", 1, [0.0, 0.0]), pad("B", 1, [10.0, 0.0])] {
            b.footprints.insert(f.reference.clone(), f);
        }
        for s in [
            seg("ab1", [0.0, 0.0], [5.0, 0.0], false),
            seg("ab2", [5.0, 0.0], [10.0, 0.0], false),
            seg("stub1", [5.0, 0.0], [5.0, 3.0], false),
            seg("stub2", [5.0, 3.0], [6.0, 4.0], false),
            seg("float", [20.0, 20.0], [22.0, 20.0], false),
            seg("lockfloat", [30.0, 20.0], [32.0, 20.0], true),
        ] {
            b.segments.insert(s.id, s);
        }
        b
    }

    #[test]
    fn keeps_the_join_and_drops_stubs_and_floaters() {
        let b = board();
        let (pg, _, _) = NetCopper::of(&b, 1).split_groups();
        assert_eq!(pg[0], pg[1], "the two pads are joined");
        let (s, v) = prune(&b, 1, &BTreeSet::new());
        let mut got: Vec<ItemId> = s.clone();
        got.sort_unstable();
        let mut want: Vec<ItemId> = ["stub1", "stub2", "float"].iter().map(|x| fnv1a64(x)).collect();
        want.sort_unstable();
        assert_eq!(got, want);
        assert!(v.is_empty());
    }

    #[test]
    fn a_bad_piece_takes_its_dead_end_with_it() {
        let b = board();
        let bad: BTreeSet<ItemId> = [fnv1a64("ab2")].into();
        let (s, _) = prune(&b, 1, &bad);
        // ab2 is bad; ab1 is then a dead end from A.
        assert!(s.contains(&fnv1a64("ab2")) && s.contains(&fnv1a64("ab1")));
        assert!(!s.contains(&fnv1a64("lockfloat")), "locked copper stays");
    }
    /// A router track: grid steps of 0.1 mm, narrower than they are wide.
    fn steps(name: &str, pts: &[[f64; 2]]) -> Vec<TrackSegment> {
        pts.windows(2).enumerate().map(|(i, w)| seg(&format!("{name}{i}"), w[0], w[1], false)).collect()
    }

    #[test]
    fn a_stub_of_short_router_steps_is_still_a_dead_end() {
        let mut b = board();
        b.segments.retain(|_, s| s.start[1] == 0.0 && s.end[1] == 0.0);
        // A pad-to-pad join that starts and ends with 0.1 mm steps.
        let join = steps("join", &[[0.0, 0.0], [0.1, 0.0], [0.1, 0.1], [9.9, 0.1], [10.0, 0.0]]);
        // A stub off the join whose free end is a 0.1 mm step, and one
        // ending at a via with a short step out of it that leads nowhere.
        let stub = steps("stub", &[[5.0, 0.0], [5.0, 3.0], [5.1, 3.1], [5.2, 3.1]]);
        let via_stub = steps("vstub", &[[6.0, 0.0], [6.0, 2.0], [6.2, 2.2]]);
        for s in join.iter().chain(&stub).chain(&via_stub) {
            b.segments.insert(s.id, s.clone());
        }
        let v = Via {
            id: fnv1a64("v"),
            kicad_uuid: None,
            net_id: 1,
            position: [6.0, 2.0],
            diameter_mm: 0.6,
            drill_mm: 0.3,
            start_layer: LayerId::FCu,
            end_layer: LayerId::BCu,
            locked: false,
        };
        b.vias.insert(v.id, v);
        let (s, v) = prune(&b, 1, &BTreeSet::new());
        for x in join.iter() {
            assert!(!s.contains(&x.id), "the join stays");
        }
        for x in stub.iter().chain(&via_stub) {
            assert!(s.contains(&x.id), "stub step {:?}->{:?} removed", x.start, x.end);
        }
        assert_eq!(v, vec![fnv1a64("v")], "the via goes with its stub");
    }
}
