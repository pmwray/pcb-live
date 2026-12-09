//! Top-level eframe app: dock layout, persistence and the per-frame pump.

use craft_ui::docking::{
    Action, DockArea, DockStyle, Layout, Node, Permissions, Placement, Zone,
};
use craft_ui::layout::{SplitAxis, SplitSize};
use serde::{Deserialize, Serialize};

use crate::state::{Persisted, ViewerState};
use crate::{canvas, panels};

/// Change the suffix whenever `PanelId` gains a panel: a layout saved before
/// would never show it (0.1.0 saved layouts without the Assistant).
/// (v3: Router and Inspector became two panels in 0.2.6.)
const DOCK_KEY: &str = "dock_layout_v3";
const VIEWER_KEY: &str = "viewer";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PanelId {
    Canvas,
    LayersNets,
    Router,
    /// The selection, its Explain answers and part rules.
    Inspector,
    Timeline,
    /// Routed lengths and length groups (SPEC 12.4).
    Lengths,
    /// The assistant model and its download (SPEC 14.1).
    Assistant,
}

impl PanelId {
    const ALL: [PanelId; 7] = [
        PanelId::Canvas,
        PanelId::LayersNets,
        PanelId::Inspector,
        PanelId::Router,
        PanelId::Timeline,
        PanelId::Lengths,
        PanelId::Assistant,
    ];

    fn label(&self) -> String {
        match self {
            PanelId::Canvas => "Board",
            PanelId::LayersNets => "Layers & Nets",
            PanelId::Router => "Router",
            PanelId::Inspector => "Inspector",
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
        second: Box::new(Node::Tabs { panels: vec![PanelId::Inspector, PanelId::Router], active: 0 }),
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

/// Whether `layout` shows the board and nothing else.
fn is_board_only(layout: &Layout<PanelId>) -> bool {
    PanelId::ALL.iter().all(|p| layout.contains(p) == (*p == PanelId::Canvas))
}

/// The window's width at start-up. On the web the first frame can run before
/// the canvas is sized to the page (it starts at the browser's default 300 px),
/// so the browser window's own width is used there.
fn start_width(ui: &egui::Ui) -> f32 {
    #[cfg(target_arch = "wasm32")]
    if let Some(w) = web_sys::window().and_then(|w| w.inner_width().ok()).and_then(|w| w.as_f64()) {
        return w as f32;
    }
    ui.max_rect().width()
}

pub struct PcbLiveApp {
    dock: Layout<PanelId>,
    view: ViewerState,
    /// Whether the first frame has checked the window width.
    sized: bool,
    /// The layout to save while a narrow start shows the board alone, so a
    /// phone visit never leaves a wide window with no panels.
    wide: Option<Layout<PanelId>>,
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
        Self { dock, view: ViewerState::new(persisted, Some(cc.egui_ctx.clone())), sized: false, wide: None }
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
                            PanelId::Router | PanelId::Inspector => Placement::Split(Zone::Right),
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
            // The build's version, so it's plain which release is running.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(egui::RichText::new(concat!("pcb-live ", env!("CARGO_PKG_VERSION"))).small())
                    .on_hover_text("The version of this viewer");
            });
        });
    }
}

impl eframe::App for PcbLiveApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let time = ui.input(|i| i.time);
        if !self.sized {
            self.sized = true;
            if start_width(ui) < NARROW_PX {
                self.wide = Some(std::mem::replace(&mut self.dock, board_only()));
            } else if is_board_only(&self.dock) {
                // Saved by an older version after a narrow start: a wide
                // window gets its panels back.
                self.dock = default_layout();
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
                    PanelId::Router => panels::router(ui, view),
                    PanelId::Inspector => panels::inspector_panel(ui, view),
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
        // The narrow start's board-only layout is for this visit only; once a
        // panel is opened, the layout is the user's own and is saved.
        match &self.wide {
            Some(wide) if is_board_only(&self.dock) => eframe::set_value(storage, DOCK_KEY, wide),
            _ => {
                self.wide = None;
                eframe::set_value(storage, DOCK_KEY, &self.dock);
            }
        }
        eframe::set_value(storage, VIEWER_KEY, &self.view.persisted());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn board_only_is_told_apart_from_the_default() {
        assert!(is_board_only(&board_only()));
        assert!(!is_board_only(&default_layout()));
        for p in PanelId::ALL {
            assert!(default_layout().contains(&p), "{p:?} missing from the default layout");
        }
    }
}
