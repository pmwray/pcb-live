//! Top-level eframe app: dock layout, persistence and the per-frame pump.

use craft_ui::docking::{
    Action, DockArea, DockStyle, Layout, Node, Permissions, Placement, Zone,
};
use craft_ui::layout::{SplitAxis, SplitSize};
use serde::{Deserialize, Serialize};

use crate::state::{Persisted, ViewerState};
use crate::{canvas, panels};

const DOCK_KEY: &str = "dock_layout";
const VIEWER_KEY: &str = "viewer";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PanelId {
    Canvas,
    LayersNets,
    RouterInspector,
    Timeline,
    /// Routed lengths and length groups (SPEC 12.4).
    Lengths,
    /// The assistant model and its download (SPEC 14.1).
    Assistant,
}

impl PanelId {
    const ALL: [PanelId; 6] = [
        PanelId::Canvas,
        PanelId::LayersNets,
        PanelId::RouterInspector,
        PanelId::Timeline,
        PanelId::Lengths,
        PanelId::Assistant,
    ];

    fn label(&self) -> String {
        match self {
            PanelId::Canvas => "Board",
            PanelId::LayersNets => "Layers & Nets",
            PanelId::RouterInspector => "Router & Inspector",
            PanelId::Timeline => "Timeline & Agent Log",
            PanelId::Lengths => "Lengths",
            PanelId::Assistant => "Assistant",
        }
        .to_string()
    }
}

fn tabs(p: PanelId) -> Box<Node<PanelId>> {
    Box::new(Node::Tabs { panels: vec![p], active: 0 })
}

fn default_layout() -> Layout<PanelId> {
    let centre = Node::Split {
        axis: SplitAxis::Horizontal,
        size: SplitSize::FixedSecond(300.0),
        first: tabs(PanelId::Canvas),
        second: tabs(PanelId::RouterInspector),
    };
    let upper = Node::Split {
        axis: SplitAxis::Horizontal,
        size: SplitSize::FixedFirst(260.0),
        first: tabs(PanelId::LayersNets),
        second: Box::new(centre),
    };
    Layout {
        root: Some(Node::Split {
            axis: SplitAxis::Vertical,
            size: SplitSize::FixedSecond(200.0),
            first: Box::new(upper),
            second: Box::new(Node::Tabs { panels: vec![PanelId::Timeline, PanelId::Lengths, PanelId::Assistant], active: 0 }),
        }),
        floating: Vec::new(),
    }
}

/// Phones and narrow windows start with only the board (SPEC 11.13).
const NARROW_PX: f32 = 700.0;

fn board_only() -> Layout<PanelId> {
    Layout { root: Some(*tabs(PanelId::Canvas)), floating: Vec::new() }
}

pub struct PcbLiveApp {
    dock: Layout<PanelId>,
    view: ViewerState,
    /// Whether the first frame has checked the window width.
    sized: bool,
}

impl PcbLiveApp {
    /// Like `new`, then connect to the bridge at `url` (if any) at once.
    pub fn with_connect(cc: &eframe::CreationContext<'_>, url: Option<String>) -> Self {
        let mut app = Self::new(cc);
        if let Some(url) = url {
            app.view.ws_url = url;
            app.view.connect(&cc.egui_ctx, 0.0);
        }
        app
    }

    /// Like `new`, then open the board file at `path`.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn with_file(cc: &eframe::CreationContext<'_>, path: &std::path::Path) -> Self {
        let mut app = Self::new(cc);
        app.view.open_path(0.0, path);
        app
    }

    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let (dock, persisted) = match cc.storage {
            Some(s) => (
                eframe::get_value::<Layout<PanelId>>(s, DOCK_KEY)
                    .filter(|l| l.validate().is_ok() && l.contains(&PanelId::Canvas))
                    .unwrap_or_else(default_layout),
                eframe::get_value::<Persisted>(s, VIEWER_KEY).unwrap_or_default(),
            ),
            None => (default_layout(), Persisted::default()),
        };
        Self { dock, view: ViewerState::new(persisted, Some(cc.egui_ctx.clone())), sized: false }
    }

    fn menu(&mut self, ui: &mut egui::Ui) {
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("View", |ui| {
                for p in PanelId::ALL {
                    let open = self.dock.contains(&p);
                    if ui.add_enabled(!open, egui::Button::new(p.label())).clicked() {
                        let anchor = if p == PanelId::Canvas { None } else { Some(PanelId::Canvas) };
                        let placement = match p {
                            PanelId::LayersNets => Placement::Split(Zone::Left),
                            PanelId::RouterInspector => Placement::Split(Zone::Right),
                            PanelId::Timeline | PanelId::Lengths | PanelId::Assistant => Placement::Split(Zone::Bottom),
                            PanelId::Canvas => Placement::Split(Zone::Center),
                        };
                        let action = match anchor {
                            Some(anchor) => Action::OpenAt { panel: p, anchor, placement },
                            None => Action::Open { panel: p, anchor: None },
                        };
                        let _ = self.dock.apply(action);
                        ui.close();
                    }
                }
                ui.separator();
                if ui.button("Reset layout").clicked() {
                    self.dock = default_layout();
                    ui.close();
                }
            });
            ui.separator();
            let (label, color) = self.view.connection_label();
            ui.label(egui::RichText::new(label).color(color).small());
        });
    }
}

impl eframe::App for PcbLiveApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let time = ui.input(|i| i.time);
        if !self.sized {
            self.sized = true;
            if ui.max_rect().width() < NARROW_PX {
                self.dock = board_only();
            }
        }
        // A .kicad_pcb dropped on the window (SPEC 11.14): the first one.
        let dropped = ui.input(|i| i.raw.dropped_files.first().cloned());
        if let Some(f) = dropped {
            // A datasheet PDF or a sidecar file goes to the part tables.
            if !self.view.drop_rules_file(time, &f) {
                self.view.open_dropped(time, f);
            }
        }
        self.view.pump(time);

        egui::Panel::top("pcb-live-menu").show(ui, |ui| self.menu(ui));
        egui::CentralPanel::default().show(ui, |ui| {
            let style = DockStyle::from_ui(ui);
            let view = &mut self.view;
            let out = DockArea::new(egui::Id::new("pcb-live-dock")).show(
                ui,
                &self.dock,
                &style,
                |p: &PanelId| p.label(),
                |p: &PanelId| if *p == PanelId::Canvas { Permissions::PROTECTED } else { Permissions::default() },
                |ui: &mut egui::Ui, p: &PanelId| match p {
                    PanelId::Canvas => canvas::show(ui, view),
                    PanelId::LayersNets => panels::layers_and_nets(ui, view),
                    PanelId::RouterInspector => panels::router_and_inspector(ui, view),
                    PanelId::Timeline => panels::timeline_and_log(ui, view),
                    PanelId::Lengths => panels::lengths(ui, view),
                    PanelId::Assistant => panels::assistant(ui, view),
                },
            );
            for action in out.actions {
                let _ = self.dock.apply_with_permissions(action, |p| {
                    if *p == PanelId::Canvas { Permissions::PROTECTED } else { Permissions::default() }
                });
            }
        });

        if self.view.router_running() && !self.view.is_paused() {
            ui.ctx().request_repaint();
        } else if self.view.layers.show_wavefront {
            // Let the wavefront fade finish.
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
        }
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, DOCK_KEY, &self.dock);
        eframe::set_value(storage, VIEWER_KEY, &self.view.persisted());
    }
}
