//! R-tree over the copper items of a board (pads, segments, vias), kept in
//! step with [`crate::history::BoardHistory`] as events are applied.

use std::collections::BTreeMap;

use rstar::primitives::{GeomWithData, Rectangle};
use rstar::{RTree, AABB};
use serde::{Deserialize, Serialize};

use crate::geometry::{dist, point_segment_distance};
use crate::model::{BoardSnapshot, Footprint, ItemId, LayerId, Pad, TrackSegment, Via};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SpatialItem {
    Segment(ItemId),
    Via(ItemId),
    Pad(ItemId),
}

type Rect = Rectangle<[f64; 2]>;
type Entry = GeomWithData<Rect, SpatialItem>;

#[derive(Debug, Clone)]
pub struct SpatialIndex {
    tree: RTree<Entry>,
    /// The exact rectangle each item was inserted with, needed to remove it.
    rects: BTreeMap<SpatialItem, Rect>,
    /// Pad ID -> owning footprint reference.
    pad_owner: BTreeMap<ItemId, String>,
}

impl Default for SpatialIndex {
    fn default() -> Self {
        Self {
            tree: RTree::new(),
            rects: BTreeMap::new(),
            pad_owner: BTreeMap::new(),
        }
    }
}

fn rect(lo: [f64; 2], hi: [f64; 2]) -> Rect {
    Rectangle::from_corners(lo, hi)
}

fn segment_rect(s: &TrackSegment) -> Rect {
    let h = s.width_mm / 2.0;
    rect(
        [s.start[0].min(s.end[0]) - h, s.start[1].min(s.end[1]) - h],
        [s.start[0].max(s.end[0]) + h, s.start[1].max(s.end[1]) + h],
    )
}

fn via_rect(v: &Via) -> Rect {
    let h = v.diameter_mm / 2.0;
    rect(
        [v.position[0] - h, v.position[1] - h],
        [v.position[0] + h, v.position[1] + h],
    )
}

fn pad_rect(p: &Pad) -> Rect {
    let (lo, hi) = p.bounds();
    rect(lo, hi)
}

impl SpatialIndex {
    /// Index every pad, segment and via of `board`.
    pub fn build(board: &BoardSnapshot) -> Self {
        let mut rects = BTreeMap::new();
        let mut pad_owner = BTreeMap::new();
        for fp in board.footprints.values() {
            for p in &fp.pads {
                rects.insert(SpatialItem::Pad(p.id), pad_rect(p));
                pad_owner.insert(p.id, fp.reference.clone());
            }
        }
        for s in board.segments.values() {
            rects.insert(SpatialItem::Segment(s.id), segment_rect(s));
        }
        for v in board.vias.values() {
            rects.insert(SpatialItem::Via(v.id), via_rect(v));
        }
        let entries = rects
            .iter()
            .map(|(item, r)| GeomWithData::new(*r, *item))
            .collect();
        Self {
            tree: RTree::bulk_load(entries),
            rects,
            pad_owner,
        }
    }

    pub fn len(&self) -> usize {
        self.rects.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rects.is_empty()
    }

    pub fn contains(&self, item: SpatialItem) -> bool {
        self.rects.contains_key(&item)
    }

    fn insert(&mut self, item: SpatialItem, r: Rect) {
        self.remove(item);
        self.tree.insert(GeomWithData::new(r, item));
        self.rects.insert(item, r);
    }

    /// Remove an item; returns whether it was indexed.
    pub fn remove(&mut self, item: SpatialItem) -> bool {
        match self.rects.remove(&item) {
            Some(r) => {
                self.tree.remove(&GeomWithData::new(r, item));
                if let SpatialItem::Pad(id) = item {
                    self.pad_owner.remove(&id);
                }
                true
            }
            None => false,
        }
    }

    pub fn upsert_segment(&mut self, s: &TrackSegment) {
        self.insert(SpatialItem::Segment(s.id), segment_rect(s));
    }

    pub fn upsert_via(&mut self, v: &Via) {
        self.insert(SpatialItem::Via(v.id), via_rect(v));
    }

    /// Re-index a footprint's pads after it moved.
    pub fn update_footprint(&mut self, fp: &Footprint) {
        for p in &fp.pads {
            self.insert(SpatialItem::Pad(p.id), pad_rect(p));
            self.pad_owner.insert(p.id, fp.reference.clone());
        }
    }

    /// Reference of the footprint that owns a pad.
    pub fn pad_owner(&self, pad_id: ItemId) -> Option<&str> {
        self.pad_owner.get(&pad_id).map(String::as_str)
    }

    /// Look up a pad by ID through the owner map.
    pub fn find_pad<'a>(&self, board: &'a BoardSnapshot, pad_id: ItemId) -> Option<&'a Pad> {
        let owner = self.pad_owner.get(&pad_id)?;
        board
            .footprints
            .get(owner)?
            .pads
            .iter()
            .find(|p| p.id == pad_id)
    }

    /// Items whose bounding boxes intersect the rectangle, sorted.
    pub fn query_rect(&self, min: [f64; 2], max: [f64; 2]) -> Vec<SpatialItem> {
        let env = AABB::from_corners(min, max);
        let mut v: Vec<SpatialItem> = self
            .tree
            .locate_in_envelope_intersecting(&env)
            .map(|e| e.data)
            .collect();
        v.sort();
        v
    }

    /// Every indexed item, sorted.
    pub fn all_items(&self) -> Vec<SpatialItem> {
        self.rects.keys().copied().collect()
    }

    /// The item under `p`: the one whose copper edge is nearest, within
    /// `tolerance` mm. Optionally only items on `layer`.
    pub fn hit_test(
        &self,
        board: &BoardSnapshot,
        p: [f64; 2],
        tolerance: f64,
        layer: Option<LayerId>,
    ) -> Option<SpatialItem> {
        let cands = self.query_rect(
            [p[0] - tolerance, p[1] - tolerance],
            [p[0] + tolerance, p[1] + tolerance],
        );
        let mut best: Option<(f64, SpatialItem)> = None;
        for item in cands {
            let d = match item {
                SpatialItem::Segment(id) => {
                    let Some(s) = board.segments.get(&id) else { continue };
                    if layer.is_some_and(|l| l != s.layer) {
                        continue;
                    }
                    point_segment_distance(p, s.start, s.end) - s.width_mm / 2.0
                }
                SpatialItem::Via(id) => {
                    let Some(v) = board.vias.get(&id) else { continue };
                    if layer.is_some_and(|l| !v.on_layer(l)) {
                        continue;
                    }
                    dist(p, v.position) - v.diameter_mm / 2.0
                }
                SpatialItem::Pad(id) => {
                    let Some(pad) = self.find_pad(board, id) else { continue };
                    if layer.is_some_and(|l| !pad.on_layer(l)) {
                        continue;
                    }
                    if pad.contains(p, 0.0) {
                        0.0
                    } else {
                        dist(p, pad.position) - pad.size_mm[0].min(pad.size_mm[1]) / 2.0
                    }
                }
            };
            let d = d.max(0.0);
            if d <= tolerance && best.is_none_or(|(bd, bi)| d < bd || (d == bd && item < bi)) {
                best = Some((d, item));
            }
        }
        best.map(|(_, i)| i)
    }
}
