use std::collections::BTreeMap;

use pcb_core::{BoardSnapshot, LayerId, NetClass, NetId, Pad};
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
    /// Per-net sizes; the first matching class wins (SPEC 11.6).
    pub net_classes: Vec<NetClass>,
    /// Keep each net's copper that is still good, and route only what is
    /// missing (SPEC 11.8). Off: rip up every unlocked item of the net.
    pub keep_valid_copper: bool,
    /// Route only this airwire (SPEC 12.1): nothing is ripped up or pruned.
    pub connection: Option<pcb_core::Connection>,
    /// Pads of moved parts at their old places. Copper of their plane
    /// nets (nets with a copper zone, left out of the run) that led only
    /// to them is cleared, and each moved pad that no longer reaches its
    /// plane gets a new via into it.
    pub vacated_pads: Vec<Pad>,
    /// Refill the copper zones (and publish `ZonesRefilled`) before
    /// routing, after clearing what the run rips up.
    pub refill_zones_first: bool,
    /// Companion and decoupling-check distances (SPEC 13.3).
    #[serde(default)]
    pub decoupling: pcb_core::placement::DecouplingConfig,
    /// Part requirement tables (SPEC 14.8a); the DRC checks their
    /// confirmed rules.
    #[serde(default)]
    pub part_rules: Vec<pcb_core::part_rules::PartRules>,
}

/// The sizes one net routes with.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NetSizes {
    pub trace_width_mm: f64,
    pub clearance_mm: f64,
    pub via_diameter_mm: f64,
    pub via_drill_mm: f64,
}

impl RouteConfig {
    /// The sizes for a net, from its class or the run's defaults.
    pub fn sizes_for(&self, net_name: &str) -> NetSizes {
        match NetClass::find(&self.net_classes, net_name) {
            Some(c) => NetSizes {
                trace_width_mm: c.trace_width_mm,
                clearance_mm: c.clearance_mm,
                via_diameter_mm: c.via_diameter_mm,
                via_drill_mm: c.via_drill_mm,
            },
            None => self.default_sizes(),
        }
    }

    pub fn default_sizes(&self) -> NetSizes {
        NetSizes {
            trace_width_mm: self.trace_width_mm,
            clearance_mm: self.clearance_mm,
            via_diameter_mm: self.via_diameter_mm,
            via_drill_mm: self.via_drill_mm,
        }
    }

    /// Clearance of each net with a class whose clearance differs from
    /// the default.
    pub fn net_clearances(&self, board: &BoardSnapshot) -> BTreeMap<NetId, f64> {
        board
            .nets
            .iter()
            .filter_map(|(id, name)| NetClass::find(&self.net_classes, name).map(|c| (*id, c.clearance_mm)))
            .collect()
    }

    /// This config with one net's sizes as the run's sizes.
    pub fn with_sizes(&self, s: NetSizes) -> RouteConfig {
        RouteConfig {
            trace_width_mm: s.trace_width_mm,
            clearance_mm: s.clearance_mm,
            via_diameter_mm: s.via_diameter_mm,
            via_drill_mm: s.via_drill_mm,
            ..self.clone()
        }
    }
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
            net_classes: Vec::new(),
            keep_valid_copper: false,
            connection: None,
            vacated_pads: Vec::new(),
            refill_zones_first: false,
            decoupling: Default::default(),
            part_rules: Vec::new(),
        }
    }
}
