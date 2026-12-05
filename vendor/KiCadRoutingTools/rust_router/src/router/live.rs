//! pcb-live patch: the A* search, one open-set pop at a time.
//!
//! `GridRouter::route_multi` runs `GridSearch::step` in a tight loop until it
//! finds a path. A live viewer needs to stop between steps (pause, single
//! step), see which cells were expanded (the search wavefront) and see the
//! best path so far. `LiveSearch` wraps the same `GridSearch` and the same
//! `step`, so a path found here is the one `route_multi` would return for
//! the same inputs; nothing in the search itself is changed.

use super::{GridRouter, GridSearch, SearchOptions, SearchStep, TrackMarginArg};
use crate::obstacle_map::GridObstacleMap;
use crate::types::NullSink;

/// A grid cell: (gx, gy, layer index).
pub type Cell = (i32, i32, u8);

/// Per-search options that `route_multi` takes as arguments.
#[derive(Debug, Clone)]
pub struct SearchParams {
    pub max_iterations: u32,
    /// Extra half-width reserved for wide tracks, in fractional grid cells.
    pub track_margin_cells: f64,
    /// Cells around the path's own vias that the path may not re-enter.
    pub via_exclusion_radius: i32,
}

impl Default for SearchParams {
    fn default() -> Self {
        Self { max_iterations: 200_000, track_margin_cells: 0.0, via_exclusion_radius: 0 }
    }
}

/// Outcome of one [`LiveSearch::step`].
#[derive(Debug, Clone, PartialEq)]
pub enum LiveStep {
    /// This cell was expanded.
    Expanded(Cell),
    /// The pop was a duplicate (already closed); nothing was expanded.
    Skipped,
    /// A target was reached; the path runs from a source to that target.
    Found(Vec<Cell>),
    /// No path: the iteration budget ran out, or (`exhausted`) the open set
    /// ran dry.
    Failed { iterations: u32, exhausted: bool },
}

/// A resumable A* search between `sources` and `targets`.
pub struct LiveSearch {
    search: GridSearch,
    sink: NullSink,
}

impl LiveSearch {
    pub fn new(router: &GridRouter, sources: Vec<Cell>, targets: Vec<Cell>, params: &SearchParams) -> Self {
        let opts = SearchOptions::new(
            false,
            params.via_exclusion_radius,
            None,
            None,
            2,
            TrackMarginArg::Scalar(params.track_margin_cells),
        );
        let mut sink = NullSink;
        let search = GridSearch::new(router, sources, targets, params.max_iterations, opts, &mut sink);
        Self { search, sink }
    }

    /// Pop and process one open-set entry.
    pub fn step(&mut self, router: &GridRouter, obstacles: &GridObstacleMap) -> LiveStep {
        // `step` pops the open-set top, so peek first to know which cell it is.
        let next = self.search.open_set.peek().map(|e| (e.state.gx, e.state.gy, e.state.layer));
        match self.search.step(router, obstacles, &mut self.sink) {
            SearchStep::Progress => match next {
                Some(cell) => LiveStep::Expanded(cell),
                None => LiveStep::Skipped,
            },
            SearchStep::Skipped => LiveStep::Skipped,
            SearchStep::Found(goal, _g) => LiveStep::Found(self.search.store.reconstruct_path(goal)),
            SearchStep::IterationCap => LiveStep::Failed { iterations: self.search.iterations, exhausted: false },
            SearchStep::Exhausted => LiveStep::Failed { iterations: self.search.iterations, exhausted: true },
        }
    }

    /// Open-set pops so far (the same count `route_multi` reports).
    pub fn iterations(&self) -> u32 {
        self.search.iterations
    }

    /// Best known path from a source to `cell` (just `cell` if it was never
    /// reached).
    pub fn path_to(&mut self, cell: Cell) -> Vec<Cell> {
        let idx = self.search.store.ensure_index(cell.0, cell.1, cell.2);
        self.search.store.reconstruct_path(idx)
    }

    /// Up to `limit` cells of the current open set (the search frontier), in
    /// heap order.
    pub fn open_cells(&self, limit: usize) -> Vec<Cell> {
        self.search
            .open_set
            .iter()
            .take(limit)
            .map(|e| (e.state.gx, e.state.gy, e.state.layer))
            .collect()
    }
}
