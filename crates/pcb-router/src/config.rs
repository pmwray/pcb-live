use pcb_core::{LayerId, NetId};
use serde::{Deserialize, Serialize};

/// Settings for one routing run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteConfig {
    /// Stage ID for `StageStarted` / `StageCompleted`; also seeds item IDs,
    /// so give every run its own.
    pub stage_id: String,
    pub label: String,
    pub trace_width_mm: f64,
    pub clearance_mm: f64,
    pub via_diameter_mm: f64,
    pub via_drill_mm: f64,
    /// Via penalty, in grid steps of detour it is worth (KRT's `via_cost`).
    pub via_cost: i32,
    pub grid_step_mm: f64,
    /// Copper-to-board-edge clearance.
    pub edge_clearance_mm: f64,
    /// A* heuristic weight (KRT default 2.3; 1.0 is plain A*).
    pub h_weight: f32,
    /// Cost of a 45-degree turn, in KRT cost units (1000 = one grid step).
    pub turn_cost: i32,
    /// Open-set pops allowed per connection before giving up.
    pub max_iterations: u32,
    /// Copper layers the router may not use (planes, for example).
    pub excluded_layers: Vec<LayerId>,
    /// Skip GND, +3V3 and other power-named nets (left to planes).
    pub skip_power_nets: bool,
    /// Nets to route. `None`: every net that still has airwires.
    pub nets: Option<Vec<NetId>>,
}

impl Default for RouteConfig {
    fn default() -> Self {
        Self {
            stage_id: "embedded-route".into(),
            label: "Embedded router".into(),
            trace_width_mm: 0.2,
            clearance_mm: 0.127,
            via_diameter_mm: 0.6,
            via_drill_mm: 0.3,
            via_cost: 50,
            grid_step_mm: 0.1,
            edge_clearance_mm: 0.3,
            h_weight: 2.3,
            turn_cost: 1000,
            max_iterations: 400_000,
            excluded_layers: Vec::new(),
            skip_power_nets: true,
            nets: None,
        }
    }
}
