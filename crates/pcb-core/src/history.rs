//! Event-sourced board state with deterministic replay (SPEC 4.4).
//!
//! [`BoardHistory`] keeps every [`EventEnvelope`], a [`BoardSnapshot`] at each
//! `BoardLoaded` and every 500th event, and two states:
//!
//! * the **head**: every event applied, always current;
//! * the **view**: events up to `cursor_seq`, what the viewer draws.
//!
//! While the cursor follows the head, new events are applied to both.
//! Seeking restores the nearest snapshot at or before the target and replays
//! forward from there (or replays straight on from the view when that is
//! closer), so any seq always gives the same state.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::events::{BoardEvent, EventEnvelope, EventSource, Severity};
use crate::model::{BoardSnapshot, ItemId, LayerId, NetId};
use crate::rules::DrcMarker;
use crate::ratsnest::{Airwire, RatsnestCache};
use crate::spatial::{SpatialIndex, SpatialItem};

/// Default spacing of snapshots, in events.
pub const SNAPSHOT_INTERVAL: usize = 500;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnnotationState {
    pub id: String,
    pub x_mm: f64,
    pub y_mm: f64,
    pub text: String,
    pub severity: Severity,
    pub seq: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SuggestionStatus {
    Pending,
    Accepted,
    Rejected,
}

/// A placement Claude Code proposed (SPEC 11.10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SuggestionState {
    pub id: String,
    pub reference: String,
    pub x_mm: f64,
    pub y_mm: f64,
    pub rotation_deg: f64,
    pub layer: LayerId,
    pub reason: String,
    pub seq: u64,
    pub status: SuggestionStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StageMetrics {
    pub completed_seq: u64,
    pub routed_nets: usize,
    pub unrouted_nets: usize,
    pub drc_violations: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StageRecord {
    pub stage_id: String,
    pub label: String,
    pub metadata: serde_json::Value,
    pub started_seq: u64,
    pub completed: Option<StageMetrics>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WavefrontOverlay {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub net_id: NetId,
    pub layer: LayerId,
    pub explored_cells: Vec<[f32; 2]>,
    pub active_path: Vec<[f32; 2]>,
}

/// Everything about the state that is not board geometry.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StateMeta {
    /// Seq of the last event applied (0 = none).
    pub seq: u64,
    /// Seq of the `BoardLoaded` the current board came from.
    pub loaded_seq: Option<u64>,
    /// Seq that created or last changed each item (for diff highlighting).
    pub segment_seq: BTreeMap<ItemId, u64>,
    pub via_seq: BTreeMap<ItemId, u64>,
    pub pad_seq: BTreeMap<ItemId, u64>,
    pub footprint_seq: BTreeMap<String, u64>,
    pub annotations: BTreeMap<String, AnnotationState>,
    pub stages: Vec<StageRecord>,
    pub wavefront: Option<WavefrontOverlay>,
    /// Seq of each net's latest rip-up.
    pub ripped_up: BTreeMap<NetId, u64>,
    /// Seq of the event that last changed any zone (`BoardLoaded` or
    /// `ZonesRefilled`), so zone drawing knows when to rebuild.
    #[serde(default)]
    pub zones_seq: Option<u64>,
    /// Seq and markers of the latest `DrcReported`.
    #[serde(default)]
    pub drc: Option<(u64, Vec<DrcMarker>)>,
    /// Placement suggestions by id.
    #[serde(default)]
    pub suggestions: BTreeMap<String, SuggestionState>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BoardState {
    pub board: BoardSnapshot,
    pub meta: StateMeta,
}

/// What an applied event changed, so the index and ratsnest can follow.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    None,
    Reloaded,
    FootprintMoved { reference: String, nets: Vec<NetId> },
    SegmentUpserted { id: ItemId, old_net: Option<NetId>, net: NetId },
    SegmentRemoved { id: ItemId, net: NetId },
    ViaUpserted { id: ItemId, old_net: Option<NetId>, net: NetId },
    ViaRemoved { id: ItemId, net: NetId },
    NetRippedUp { net: NetId, segments: Vec<ItemId>, vias: Vec<ItemId> },
    ZonesRefilled { nets: Vec<NetId> },
}

impl BoardState {
    /// Apply one event. Unknown references and IDs are ignored.
    pub fn apply(&mut self, env: &EventEnvelope) -> Change {
        let seq = env.seq;
        self.meta.seq = seq;
        let m = &mut self.meta;
        let b = &mut self.board;
        match &env.event {
            BoardEvent::BoardLoaded(snapshot) => {
                *b = snapshot.clone();
                for fp in b.footprints.values_mut() {
                    fp.recompute_pads();
                }
                *m = StateMeta {
                    seq,
                    loaded_seq: Some(seq),
                    segment_seq: b.segments.keys().map(|k| (*k, seq)).collect(),
                    via_seq: b.vias.keys().map(|k| (*k, seq)).collect(),
                    pad_seq: b.pads().map(|p| (p.id, seq)).collect(),
                    footprint_seq: b.footprints.keys().map(|k| (k.clone(), seq)).collect(),
                    zones_seq: Some(seq),
                    ..StateMeta::default()
                };
                Change::Reloaded
            }
            BoardEvent::StageStarted {
                stage_id,
                label,
                metadata,
            } => {
                m.stages.push(StageRecord {
                    stage_id: stage_id.clone(),
                    label: label.clone(),
                    metadata: metadata.clone(),
                    started_seq: seq,
                    completed: None,
                });
                Change::None
            }
            BoardEvent::StageCompleted {
                stage_id,
                routed_nets,
                unrouted_nets,
                drc_violations,
            } => {
                let metrics = StageMetrics {
                    completed_seq: seq,
                    routed_nets: *routed_nets,
                    unrouted_nets: *unrouted_nets,
                    drc_violations: *drc_violations,
                };
                match m
                    .stages
                    .iter_mut()
                    .rev()
                    .find(|s| &s.stage_id == stage_id && s.completed.is_none())
                {
                    Some(s) => s.completed = Some(metrics),
                    None => m.stages.push(StageRecord {
                        stage_id: stage_id.clone(),
                        label: stage_id.clone(),
                        metadata: serde_json::Value::Null,
                        started_seq: seq,
                        completed: Some(metrics),
                    }),
                }
                Change::None
            }
            BoardEvent::FootprintMoved {
                reference,
                x_mm,
                y_mm,
                rotation_deg,
                layer,
            } => {
                let Some(fp) = b.footprints.get_mut(reference) else {
                    return Change::None;
                };
                let side = |l: LayerId| l == LayerId::FCu || l == LayerId::BCu;
                if side(fp.layer) && side(*layer) && fp.layer != *layer {
                    fp.mirror_pads_to_other_side();
                }
                fp.position = [*x_mm, *y_mm];
                fp.rotation_deg = *rotation_deg;
                fp.layer = *layer;
                fp.recompute_pads();
                let mut nets: Vec<NetId> = fp.pads.iter().map(|p| p.net_id).collect();
                nets.sort_unstable();
                nets.dedup();
                for p in &fp.pads {
                    m.pad_seq.insert(p.id, seq);
                }
                m.footprint_seq.insert(reference.clone(), seq);
                Change::FootprintMoved {
                    reference: reference.clone(),
                    nets,
                }
            }
            BoardEvent::NetRippedUp { net_id, net_name } => {
                // Locked copper stays (SPEC 11.7).
                let segments: Vec<ItemId> = b
                    .segments
                    .values()
                    .filter(|s| s.net_id == *net_id && !s.locked)
                    .map(|s| s.id)
                    .collect();
                let vias: Vec<ItemId> = b
                    .vias
                    .values()
                    .filter(|v| v.net_id == *net_id && !v.locked)
                    .map(|v| v.id)
                    .collect();
                for id in &segments {
                    b.segments.remove(id);
                    m.segment_seq.remove(id);
                }
                for id in &vias {
                    b.vias.remove(id);
                    m.via_seq.remove(id);
                }
                if !net_name.is_empty() {
                    b.nets.entry(*net_id).or_insert_with(|| net_name.clone());
                }
                m.ripped_up.insert(*net_id, seq);
                Change::NetRippedUp {
                    net: *net_id,
                    segments,
                    vias,
                }
            }
            BoardEvent::SegmentAdded(s) => {
                let old_net = b.segments.insert(s.id, s.clone()).map(|o| o.net_id);
                m.segment_seq.insert(s.id, seq);
                Change::SegmentUpserted {
                    id: s.id,
                    old_net,
                    net: s.net_id,
                }
            }
            BoardEvent::SegmentRemoved { segment_id } => match b.segments.remove(segment_id) {
                Some(s) => {
                    m.segment_seq.remove(segment_id);
                    Change::SegmentRemoved {
                        id: *segment_id,
                        net: s.net_id,
                    }
                }
                None => Change::None,
            },
            BoardEvent::ViaPlaced(v) => {
                let old_net = b.vias.insert(v.id, v.clone()).map(|o| o.net_id);
                m.via_seq.insert(v.id, seq);
                Change::ViaUpserted {
                    id: v.id,
                    old_net,
                    net: v.net_id,
                }
            }
            BoardEvent::ViaRemoved { via_id } => match b.vias.remove(via_id) {
                Some(v) => {
                    m.via_seq.remove(via_id);
                    Change::ViaRemoved {
                        id: *via_id,
                        net: v.net_id,
                    }
                }
                None => Change::None,
            },
            BoardEvent::SearchWavefront {
                net_id,
                layer,
                explored_cells,
                active_path,
            } => {
                m.wavefront = Some(WavefrontOverlay {
                    seq,
                    timestamp_ms: env.timestamp_ms,
                    net_id: *net_id,
                    layer: *layer,
                    explored_cells: explored_cells.clone(),
                    active_path: active_path.clone(),
                });
                Change::None
            }
            BoardEvent::AnnotationAdded {
                id,
                x_mm,
                y_mm,
                text,
                severity,
            } => {
                m.annotations.insert(
                    id.clone(),
                    AnnotationState {
                        id: id.clone(),
                        x_mm: *x_mm,
                        y_mm: *y_mm,
                        text: text.clone(),
                        severity: *severity,
                        seq,
                    },
                );
                Change::None
            }
            BoardEvent::AnnotationCleared { id } => {
                match id {
                    Some(id) => {
                        m.annotations.remove(id);
                    }
                    None => m.annotations.clear(),
                }
                Change::None
            }
            BoardEvent::ZonesRefilled { zones } => {
                let mut nets = Vec::new();
                for z in zones {
                    if let Some(old) = b.zones.insert(z.id, z.clone()) {
                        nets.push(old.net_id);
                    }
                    nets.push(z.net_id);
                }
                nets.sort_unstable();
                nets.dedup();
                m.zones_seq = Some(seq);
                Change::ZonesRefilled { nets }
            }
            BoardEvent::ItemsLocked { segments, vias, footprints, locked } => {
                for id in segments {
                    if let Some(s) = b.segments.get_mut(id) {
                        s.locked = *locked;
                        m.segment_seq.insert(*id, seq);
                    }
                }
                for id in vias {
                    if let Some(v) = b.vias.get_mut(id) {
                        v.locked = *locked;
                        m.via_seq.insert(*id, seq);
                    }
                }
                for r in footprints {
                    if let Some(f) = b.footprints.get_mut(r) {
                        f.locked = *locked;
                        m.footprint_seq.insert(r.clone(), seq);
                    }
                }
                Change::None
            }
            BoardEvent::DrcReported { markers, .. } => {
                m.drc = Some((seq, markers.clone()));
                Change::None
            }
            BoardEvent::PlacementSuggested { id, reference, x_mm, y_mm, rotation_deg, layer, reason } => {
                m.suggestions.insert(
                    id.clone(),
                    SuggestionState {
                        id: id.clone(),
                        reference: reference.clone(),
                        x_mm: *x_mm,
                        y_mm: *y_mm,
                        rotation_deg: *rotation_deg,
                        layer: *layer,
                        reason: reason.clone(),
                        seq,
                        status: SuggestionStatus::Pending,
                    },
                );
                Change::None
            }
            BoardEvent::PlacementSuggestionResolved { id, accepted } => {
                if let Some(s) = m.suggestions.get_mut(id) {
                    s.status = if *accepted { SuggestionStatus::Accepted } else { SuggestionStatus::Rejected };
                }
                Change::None
            }
        }
    }

    /// Seq that created or last changed an item.
    pub fn item_seq(&self, item: SpatialItem) -> Option<u64> {
        match item {
            SpatialItem::Segment(id) => self.meta.segment_seq.get(&id).copied(),
            SpatialItem::Via(id) => self.meta.via_seq.get(&id).copied(),
            SpatialItem::Pad(id) => self.meta.pad_seq.get(&id).copied(),
        }
    }
}

/// Keep the index and ratsnest in step with one applied change.
fn follow_change(state: &BoardState, change: &Change, index: &mut SpatialIndex, rn: &mut RatsnestCache) {
    let b = &state.board;
    match change {
        Change::None => {}
        Change::Reloaded => {
            *index = SpatialIndex::build(b);
            rn.mark_all();
        }
        Change::FootprintMoved { reference, nets } => {
            if let Some(fp) = b.footprints.get(reference) {
                index.update_footprint(fp);
            }
            for n in nets {
                rn.mark(*n);
            }
        }
        Change::SegmentUpserted { id, old_net, net } => {
            if let Some(s) = b.segments.get(id) {
                index.upsert_segment(s);
            }
            if let Some(o) = old_net {
                rn.mark(*o);
            }
            rn.mark(*net);
        }
        Change::SegmentRemoved { id, net } => {
            index.remove(SpatialItem::Segment(*id));
            rn.mark(*net);
        }
        Change::ViaUpserted { id, old_net, net } => {
            if let Some(v) = b.vias.get(id) {
                index.upsert_via(v);
            }
            if let Some(o) = old_net {
                rn.mark(*o);
            }
            rn.mark(*net);
        }
        Change::ViaRemoved { id, net } => {
            index.remove(SpatialItem::Via(*id));
            rn.mark(*net);
        }
        Change::NetRippedUp {
            net,
            segments,
            vias,
        } => {
            for id in segments {
                index.remove(SpatialItem::Segment(*id));
            }
            for id in vias {
                index.remove(SpatialItem::Via(*id));
            }
            rn.mark(*net);
        }
        Change::ZonesRefilled { nets } => {
            for n in nets {
                rn.mark(*n);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryError {
    /// An appended envelope's seq was not above the latest one.
    NonMonotonicSeq { latest: u64, got: u64 },
}

impl fmt::Display for HistoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HistoryError::NonMonotonicSeq { latest, got } => {
                write!(f, "event seq {got} is not above the latest seq {latest}")
            }
        }
    }
}

impl std::error::Error for HistoryError {}

#[derive(Debug, Clone)]
pub struct BoardHistory {
    pub snapshots: BTreeMap<u64, BoardSnapshot>,
    pub events: Vec<EventEnvelope>,
    pub cursor_seq: u64,
    pub diff_base_seq: Option<u64>,
    /// Non-geometry state matching each entry of `snapshots`.
    metas: BTreeMap<u64, StateMeta>,
    head: BoardState,
    view: BoardState,
    index: SpatialIndex,
    ratsnest: RatsnestCache,
    snapshot_interval: usize,
}

impl Default for BoardHistory {
    fn default() -> Self {
        Self::new()
    }
}

impl BoardHistory {
    pub fn new() -> Self {
        Self::with_snapshot_interval(SNAPSHOT_INTERVAL)
    }

    /// History that snapshots every `interval` events (tests use small ones).
    pub fn with_snapshot_interval(interval: usize) -> Self {
        Self {
            snapshots: BTreeMap::new(),
            events: Vec::new(),
            cursor_seq: 0,
            diff_base_seq: None,
            metas: BTreeMap::new(),
            head: BoardState::default(),
            view: BoardState::default(),
            index: SpatialIndex::default(),
            ratsnest: RatsnestCache::default(),
            snapshot_interval: interval.max(1),
        }
    }

    /// Seq of the newest event (0 when empty).
    pub fn latest_seq(&self) -> u64 {
        self.events.last().map_or(0, |e| e.seq)
    }

    /// Seq of the oldest event kept (0 when empty).
    pub fn first_seq(&self) -> u64 {
        self.events.first().map_or(0, |e| e.seq)
    }

    pub fn is_following(&self) -> bool {
        self.cursor_seq >= self.latest_seq()
    }

    /// Assign the next seq to an event and append it.
    pub fn publish(&mut self, source: EventSource, event: BoardEvent, timestamp_ms: u64) -> EventEnvelope {
        let env = EventEnvelope {
            seq: self.latest_seq() + 1,
            timestamp_ms,
            source,
            event,
        };
        self.append(env.clone())
            .expect("the next seq is always above the latest");
        env
    }

    /// Append an envelope that already has a seq (e.g. from `pcb-bridge`).
    /// Gaps are allowed, going backwards is not. If the cursor was following
    /// the head, it moves to the new event.
    pub fn append(&mut self, env: EventEnvelope) -> Result<(), HistoryError> {
        let latest = self.latest_seq();
        if !self.events.is_empty() && env.seq <= latest {
            return Err(HistoryError::NonMonotonicSeq {
                latest,
                got: env.seq,
            });
        }
        let following = self.is_following();
        self.head.apply(&env);
        let is_load = matches!(env.event, BoardEvent::BoardLoaded(_));
        let seq = env.seq;
        if following {
            let change = self.view.apply(&env);
            follow_change(&self.view, &change, &mut self.index, &mut self.ratsnest);
        }
        self.events.push(env);
        if is_load || self.events.len().is_multiple_of(self.snapshot_interval) {
            self.snapshots.insert(seq, self.head.board.clone());
            self.metas.insert(seq, self.head.meta.clone());
        }
        if following {
            self.cursor_seq = seq;
        }
        Ok(())
    }

    /// Index of the first event with `seq > after`.
    fn first_after(&self, after: u64) -> usize {
        self.events.partition_point(|e| e.seq <= after)
    }

    /// Move the view to `target` (clamped to the latest seq).
    pub fn seek(&mut self, target: u64) {
        let target = target.min(self.latest_seq());
        if target == self.cursor_seq {
            return;
        }
        let checkpoint = self.snapshots.range(..=target).next_back().map(|(k, _)| *k);
        let replay_from_view = target > self.cursor_seq && checkpoint.is_none_or(|k| k <= self.cursor_seq);
        let from = if replay_from_view {
            self.cursor_seq
        } else {
            match checkpoint {
                Some(k) => {
                    self.view = BoardState {
                        board: self.snapshots[&k].clone(),
                        meta: self.metas[&k].clone(),
                    };
                    k
                }
                None => {
                    self.view = BoardState::default();
                    0
                }
            };
            self.index = SpatialIndex::build(&self.view.board);
            self.ratsnest.mark_all();
            checkpoint.unwrap_or(0)
        };
        let start = self.first_after(from);
        let end = self.first_after(target);
        for i in start..end {
            let change = self.view.apply(&self.events[i]);
            follow_change(&self.view, &change, &mut self.index, &mut self.ratsnest);
        }
        self.cursor_seq = target;
    }

    /// Jump to the head and keep following it.
    pub fn follow_live(&mut self) {
        self.seek(self.latest_seq());
    }

    /// Seq of the next event after the cursor, if any.
    pub fn next_event_seq(&self) -> Option<u64> {
        self.events.get(self.first_after(self.cursor_seq)).map(|e| e.seq)
    }

    /// Seq of the event before the one at the cursor (0 for the start).
    pub fn prev_event_seq(&self) -> u64 {
        let i = self.first_after(self.cursor_seq);
        if i >= 2 {
            self.events[i - 2].seq
        } else {
            0
        }
    }

    pub fn step_forward(&mut self) {
        if let Some(s) = self.next_event_seq() {
            self.seek(s);
        }
    }

    pub fn step_back(&mut self) {
        let s = self.prev_event_seq();
        self.seek(s);
    }

    /// The event with this exact seq.
    pub fn event(&self, seq: u64) -> Option<&EventEnvelope> {
        self.events
            .binary_search_by_key(&seq, |e| e.seq)
            .ok()
            .map(|i| &self.events[i])
    }

    /// State at the cursor (what the viewer draws).
    pub fn state(&self) -> &BoardState {
        &self.view
    }

    /// State with every event applied.
    pub fn head(&self) -> &BoardState {
        &self.head
    }

    /// Spatial index of the view state.
    pub fn index(&self) -> &SpatialIndex {
        &self.index
    }

    /// Ratsnest of the view state, recomputing dirty nets first.
    pub fn ratsnest(&mut self) -> &BTreeMap<NetId, Vec<Airwire>> {
        self.ratsnest.refresh(&self.view.board)
    }

    pub fn set_diff_base(&mut self, base: Option<u64>) {
        self.diff_base_seq = base;
    }

    /// Whether an item was created or changed after the diff base.
    pub fn is_diff_new(&self, item: SpatialItem) -> bool {
        match (self.diff_base_seq, self.view.item_seq(item)) {
            (Some(base), Some(s)) => s > base,
            _ => false,
        }
    }

    /// `(seq, kind)` of the events the timeline marks: stage boundaries and
    /// footprint moves.
    pub fn timeline_markers(&self) -> Vec<(u64, &'static str)> {
        self.events
            .iter()
            .filter(|e| {
                matches!(
                    e.event,
                    BoardEvent::StageStarted { .. }
                        | BoardEvent::StageCompleted { .. }
                        | BoardEvent::FootprintMoved { .. }
                        | BoardEvent::BoardLoaded(_)
                )
            })
            .map(|e| (e.seq, e.event.kind()))
            .collect()
    }

    /// The state at `seq`, from the nearest snapshot at or before it,
    /// without moving the view.
    pub fn state_at(&self, seq: u64) -> BoardState {
        let seq = seq.min(self.latest_seq());
        let (mut s, from) = match self.snapshots.range(..=seq).next_back() {
            Some((k, b)) => (BoardState { board: b.clone(), meta: self.metas[k].clone() }, *k),
            None => (BoardState::default(), 0),
        };
        for e in &self.events[self.first_after(from)..self.first_after(seq)] {
            s.apply(e);
        }
        s
    }

    /// Build a fresh state by applying events `..=seq` from scratch, with no
    /// snapshots. Slow; used to check `seek`.
    pub fn replay_from_scratch(&self, seq: u64) -> BoardState {
        let mut s = BoardState::default();
        for e in self.events.iter().take_while(|e| e.seq <= seq) {
            s.apply(e);
        }
        s
    }
}
