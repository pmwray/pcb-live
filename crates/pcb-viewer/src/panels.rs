//! The side and bottom dock panels (SPEC 5.1).

use egui::{vec2, Align2, Color32, CornerRadius, FontId, RichText, Sense, Stroke, Ui};
use pcb_core::{BoardEvent, DrcKind, ItemId, LayerId, NetClass, NetId, SpatialItem};

use crate::assist::ExplainTarget;
use crate::state::{Focus, NetStatus, RouteMetrics, SourceMode, ViewerState};
use crate::theme;

// ---------------------------------------------------------------------------
// Layers & Nets

pub fn layers_and_nets(ui: &mut Ui, st: &mut ViewerState) {
    ui.heading("Layers");
    let mut layers = st.board_layers();
    layers.push(LayerId::EdgeCuts);
    layers.extend(st.drawing_layers().into_iter().filter(|l| *l != LayerId::EdgeCuts));
    egui::Grid::new("layer-table").num_columns(4).spacing([6.0, 3.0]).show(ui, |ui| {
        for l in layers {
            let mut vis = st.layers.is_visible(l);
            let eye = if vis { "👁" } else { "–" };
            if ui
                .add(egui::Button::new(eye).frame(false).min_size(vec2(18.0, 16.0)))
                .on_hover_text("Show or hide")
                .clicked()
            {
                vis = !vis;
                st.layers.set_visible(l, vis);
            }
            let (r, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
            ui.painter().rect_filled(r, CornerRadius::same(2), theme::layer_color(l));
            ui.label(l.kicad_name().unwrap_or("?"));
            if l.is_copper() {
                ui.radio_value(&mut st.layers.active, l, "")
                    .on_hover_text("Active layer");
            } else {
                ui.label("");
            }
            ui.end_row();
        }
    });
    ui.checkbox(&mut st.layers.show_ratsnest, "Ratsnest");
    ui.checkbox(&mut st.layers.show_plane_ratsnest, "Plane-net ratsnest (GND, rails)");
    ui.checkbox(&mut st.layers.show_wavefront, "Search wavefront");
    ui.checkbox(&mut st.layers.show_annotations, "Annotations");
    ui.checkbox(&mut st.layers.show_grid, "Grid");
    ui.checkbox(&mut st.layers.show_drc, "DRC markers");
    ui.checkbox(&mut st.layers.show_references, "References");

    ui.separator();
    ui.heading("Nets");
    ui.add(
        egui::TextEdit::singleline(&mut st.net_filter)
            .hint_text("Filter nets")
            .desired_width(f32::INFINITY),
    );
    let filter = st.net_filter.to_lowercase();
    let nets: Vec<(NetId, String)> = st
        .history
        .state()
        .board
        .nets
        .iter()
        .filter(|(id, name)| **id != 0 && (filter.is_empty() || name.to_lowercase().contains(&filter)))
        .map(|(id, n)| (*id, n.clone()))
        .collect();
    let paired: std::collections::BTreeSet<NetId> = pcb_core::diff_pairs(&st.history.state().board, &st.router.net_classes)
        .into_iter()
        .flat_map(|(p, n)| [p, n])
        .collect();
    let rows: Vec<(NetId, String, NetStatus, f64, usize)> = nets
        .into_iter()
        .map(|(id, name)| {
            let status = st.net_status(id);
            let s = st.net_stats().get(&id).cloned().unwrap_or_default();
            (id, name, status, s.routed_len_mm, s.vias)
        })
        .collect();
    let routed = rows.iter().filter(|r| r.2 == NetStatus::Routed).count();
    ui.label(
        RichText::new(format!("{} nets, {} routed, {} open", rows.len(), routed, rows.len() - routed))
            .small()
            .weak(),
    );
    let row_h = 18.0;
    egui::ScrollArea::vertical()
        .id_salt("net-list")
        .auto_shrink([false, false])
        .show_rows(ui, row_h, rows.len(), |ui, range| {
            for (id, name, status, len, vias) in &rows[range] {
                ui.horizontal(|ui| {
                    let (txt, col) = match status {
                        NetStatus::Routed => ("Routed", Color32::from_rgb(70, 190, 100)),
                        NetStatus::Partial => ("Partial", Color32::from_rgb(230, 170, 40)),
                        NetStatus::Unrouted => ("Unrouted", Color32::from_rgb(220, 80, 80)),
                    };
                    badge(ui, txt, col);
                    let selected = st.selection.net == Some(*id);
                    let short = name.rsplit('/').next().unwrap_or(name);
                    let short = if paired.contains(id) { format!("{short} ⇄") } else { short.to_string() };
                    if ui
                        .selectable_label(selected, short)
                        .on_hover_text(format!("{name}\n{len:.2} mm routed, {vias} vias"))
                        .clicked()
                    {
                        st.selection = crate::state::Selection {
                            net: if selected { None } else { Some(*id) },
                            ..Default::default()
                        };
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new(format!("{len:.1} mm")).small().weak());
                    });
                });
            }
        });
}

fn badge(ui: &mut Ui, text: &str, color: Color32) {
    let font = FontId::proportional(10.0);
    let galley = ui.painter().layout_no_wrap(text.to_string(), font, color);
    let (r, _) = ui.allocate_exact_size(vec2(58.0, 14.0), Sense::hover());
    ui.painter().rect_filled(r, CornerRadius::same(7), theme::alpha(color, 0.18));
    ui.painter().rect_stroke(r, CornerRadius::same(7), Stroke::new(1.0, color), egui::StrokeKind::Inside);
    ui.painter().galley(r.center() - galley.size() / 2.0, galley, color);
}

// ---------------------------------------------------------------------------
// Router

pub fn router(ui: &mut Ui, st: &mut ViewerState) {
    egui::ScrollArea::vertical()
        .id_salt("router")
        .auto_shrink([false, false])
        .show(ui, |ui| router_body(ui, st));
}

// Inspector

pub fn inspector_panel(ui: &mut Ui, st: &mut ViewerState) {
    // Explain answers can run long: the panel scrolls.
    egui::ScrollArea::vertical()
        .id_salt("inspector")
        .auto_shrink([false, false])
        .show(ui, |ui| inspector(ui, st));
}

fn router_body(ui: &mut Ui, st: &mut ViewerState) {
    let time = ui.input(|i| i.time);
    let embedded = st.mode == SourceMode::Embedded;
    ui.horizontal_wrapped(|ui| {
        if ui.button("▶ Start Route").on_hover_text("Route every unfinished net of the latest board").clicked() {
            st.start_route(time);
        }
        let can = st.can_step();
        let label = if st.is_paused() { "⏵ Resume" } else { "⏸ Pause" };
        let pause_tip = if embedded { "Pause or resume the router" } else { "Pause or resume the bridge's router; paused while idle, the next route starts paused" };
        if ui.add_enabled(st.can_pause(), egui::Button::new(label)).on_hover_text(pause_tip).clicked() {
            st.toggle_pause();
        }
        if ui.add_enabled(st.router_running() && st.can_pause(), egui::Button::new("⏹ Stop")).on_hover_text("Stop routing; what is routed stays").clicked() {
            st.cancel_route();
        }
        if ui.add_enabled(can, egui::Button::new("Step Net")).on_hover_text("Pause, then finish the current net").clicked() {
            st.step_net();
        }
        if ui
            .add_enabled(can, egui::Button::new("Step Wavefront"))
            .on_hover_text("Pause, then run to the next search wavefront")
            .clicked()
        {
            st.step_wavefront();
        }
        if ui
            .add_enabled(st.selection.net.is_some(), egui::Button::new("Rip Up Selected Net"))
            .clicked()
        {
            st.rip_up_selected(time);
        }
        if ui
            .add_enabled(st.selection.net.is_some() && !st.router_running(), egui::Button::new("Route Selected Net"))
            .on_hover_text("Reroute the selected net, keeping its tracks that are still good")
            .clicked()
        {
            st.route_selected_net(time);
        }
        let can_fill = (embedded && st.has_pours() && !st.fill_running()) || st.bridge_connected();
        let fill_label = if st.fill_running() { "Filling…" } else { "Refill Zones" };
        if ui
            .add_enabled(can_fill, egui::Button::new(fill_label))
            .on_hover_text("Pour the copper zones again around the current tracks (KiCad's own fill replaces it when the sync daemon runs)")
            .clicked()
        {
            st.refill_zones(time, true);
        }
    });
    if embedded && st.scripted {
        let (done, total) = st.demo.progress();
        ui.add(egui::ProgressBar::new(done as f32 / total.max(1) as f32).text(format!(
            "Scripted demo: {done}/{total} events{}",
            if st.demo.finished() { " (done)" } else { "" }
        )));
        ui.label(RichText::new("The router's web worker could not start, so this plays a recorded route.").small().weak());
    } else {
        let rs = st.route_status.clone();
        let state = if rs.running {
            if st.is_paused() { "paused" } else { "routing" }
        } else if rs.completed.is_some() {
            "done"
        } else if !embedded && st.is_paused() {
            "paused (next route starts paused)"
        } else {
            "idle"
        };
        let who = if embedded { "rust_router" } else { "pcb-bridge" };
        let mut text = format!("{who}: {state} · {} tracks · {} vias", rs.segments, rs.vias);
        if let Some(n) = rs.nets_total {
            text += &format!(" · {n} nets");
        }
        ui.label(RichText::new(text).monospace());
        if let Some((routed, unrouted, drc)) = rs.completed {
            let color = if unrouted == 0 && drc == 0 {
                Color32::from_rgb(70, 190, 100)
            } else {
                Color32::from_rgb(230, 170, 40)
            };
            ui.label(RichText::new(format!("{routed} routed, {unrouted} unrouted, {drc} DRC")).color(color));
        }
    }
    last_reroute(ui, st);
    if embedded {
        ui.horizontal(|ui| {
            ui.label("Speed");
            ui.add(egui::Slider::new(&mut st.demo.rate, 1.0..=5000.0).logarithmic(true).suffix(" ev/s"));
        });
    } else {
        ui.label(RichText::new("Router commands and the parameters below go to pcb-bridge.").small().weak());
    }

    ui.add_space(4.0);
    egui::CollapsingHeader::new("Routing parameters")
        .default_open(true)
        .show(ui, |ui| {
            let copper: Vec<LayerId> = st.board_layers().into_iter().filter(LayerId::is_copper).collect();
            let r = &mut st.router;
            egui::Grid::new("router-params").num_columns(2).show(ui, |ui| {
                ui.label("Trace width");
                ui.add(egui::DragValue::new(&mut r.trace_width_mm).speed(0.005).range(0.05..=5.0).suffix(" mm"));
                ui.end_row();
                ui.label("Clearance");
                ui.add(egui::DragValue::new(&mut r.clearance_mm).speed(0.005).range(0.05..=5.0).suffix(" mm"));
                ui.end_row();
                ui.label("Via diameter");
                ui.add(egui::DragValue::new(&mut r.via_diameter_mm).speed(0.005).range(0.2..=5.0).suffix(" mm"));
                ui.end_row();
                ui.label("Via drill");
                ui.add(egui::DragValue::new(&mut r.via_drill_mm).speed(0.005).range(0.1..=4.0).suffix(" mm"));
                ui.end_row();
                ui.label("Via cost");
                ui.add(egui::DragValue::new(&mut r.via_cost).speed(0.5).range(0.0..=1000.0).suffix(" steps"))
                    .on_hover_text("Detour, in grid steps, a via is worth avoiding");
                ui.end_row();
                ui.label("Wavefront every");
                ui.add(egui::DragValue::new(&mut r.wavefront_interval).speed(5).range(0..=100_000).suffix(" it"))
                    .on_hover_text("Emit a SearchWavefront every N iterations (0 = off)");
                ui.end_row();
            });
            ui.checkbox(&mut r.route_power_nets, "Route power nets (GND, +3V3, ...)");
            ui.checkbox(&mut r.keep_valid_copper, "Reroute only broken copper")
                .on_hover_text("After a move, keep each net's tracks that are still good and route only what broke");
            ui.horizontal_wrapped(|ui| {
                ui.label("Route on:").on_hover_text("Untick a layer to keep the router off it (e.g. a GND plane)");
                for l in copper.iter().copied() {
                    let mut on = r.layer_allowed(l);
                    if ui.checkbox(&mut on, l.kicad_name().unwrap_or("?")).changed() {
                        r.set_layer_allowed(l, on);
                    }
                }
            });
            ui.label(RichText::new("Applied at the next Start Route (also on pcb-bridge); the wavefront interval applies live.").small().weak());
        });
    egui::CollapsingHeader::new("Net classes")
        .default_open(false)
        .show(ui, |ui| net_classes(ui, &mut st.router.net_classes));
}

fn kv(ui: &mut Ui, k: &str, v: impl Into<String>) {
    ui.label(RichText::new(k).weak());
    ui.label(v.into());
    ui.end_row();
}

/// The Last reroute table (SPEC 11.5).
fn last_reroute(ui: &mut Ui, st: &mut ViewerState) {
    let Some(r) = st.last_reroute() else { return };
    egui::CollapsingHeader::new(format!("Last reroute: {}", r.heading))
        .id_salt("last-reroute")
        .default_open(true)
        .show(ui, |ui| {
            let better = Color32::from_rgb(90, 210, 120);
            let worse = Color32::from_rgb(240, 90, 90);
            egui::Grid::new("reroute-table").num_columns(4).striped(true).show(ui, |ui| {
                for h in ["", "Before", "After", "Change"] {
                    ui.label(RichText::new(h).weak());
                }
                ui.end_row();
                let row = |ui: &mut Ui, name: &str, b: Option<f64>, a: Option<f64>, digits: usize| {
                    let f = |v: Option<f64>| v.map_or("—".to_string(), |v| format!("{v:.digits$}"));
                    ui.label(name);
                    ui.label(f(b));
                    ui.label(f(a));
                    match (b, a) {
                        (Some(b), Some(a)) => {
                            let d = a - b;
                            let c = if d < -1e-9 { better } else if d > 1e-9 { worse } else { ui.visuals().weak_text_color() };
                            ui.label(RichText::new(format!("{}{:.digits$}", if d > 0.0 { "+" } else { "" }, d)).color(c));
                        }
                        _ => {
                            ui.label("—");
                        }
                    }
                    ui.end_row();
                };
                let (b, a): (RouteMetrics, RouteMetrics) = (r.before, r.after);
                row(ui, "Track", Some(b.track_mm), Some(a.track_mm), 1);
                row(ui, "Vias", Some(b.vias as f64), Some(a.vias as f64), 0);
                row(ui, "Unrouted nets", Some(b.unrouted_nets as f64), Some(a.unrouted_nets as f64), 0);
                row(ui, "DRC", b.drc.map(|v| v as f64), a.drc.map(|v| v as f64), 0);
            });
        });
}

/// The editable net class table (SPEC 11.6).
fn net_classes(ui: &mut Ui, classes: &mut Vec<NetClass>) {
    let mut remove = None;
    egui::Grid::new("net-classes").num_columns(8).spacing([4.0, 3.0]).show(ui, |ui| {
        for h in ["Name", "Pattern", "Width", "Clear.", "Via ⌀", "Drill", "Pair gap", ""] {
            ui.label(RichText::new(h).small().weak());
        }
        ui.end_row();
        for (i, c) in classes.iter_mut().enumerate() {
            ui.add(egui::TextEdit::singleline(&mut c.name).desired_width(60.0));
            ui.add(egui::TextEdit::singleline(&mut c.pattern).desired_width(90.0))
                .on_hover_text("Comma-separated globs (* and ?), or @power for every power net");
            for v in [&mut c.trace_width_mm, &mut c.clearance_mm, &mut c.via_diameter_mm, &mut c.via_drill_mm] {
                ui.add(egui::DragValue::new(v).speed(0.005).range(0.05..=5.0).max_decimals(3));
            }
            ui.horizontal(|ui| {
                let mut on = c.diff_pair_gap_mm.is_some();
                let mut gap = c.diff_pair_gap_mm.unwrap_or(0.2);
                ui.checkbox(&mut on, "").on_hover_text("Route nets of this class as differential pairs (D+/D-, _P/_N, ...) with this gap");
                ui.add_enabled(on, egui::DragValue::new(&mut gap).speed(0.005).range(0.05..=5.0).max_decimals(3));
                c.diff_pair_gap_mm = on.then_some(gap);
            });
            if ui.small_button("×").on_hover_text("Remove this class").clicked() {
                remove = Some(i);
            }
            ui.end_row();
        }
    });
    if let Some(i) = remove {
        classes.remove(i);
    }
    ui.horizontal(|ui| {
        if ui.button("Add class").clicked() {
            let base = NetClass::defaults().remove(0);
            classes.push(NetClass { name: format!("Class {}", classes.len() + 1), pattern: String::new(), ..base });
        }
        if ui.button("Defaults").clicked() {
            *classes = NetClass::defaults();
        }
    });
    ui.label(RichText::new("A net uses the first class whose pattern matches; others use the sizes above.").small().weak());
}

/// The item a DRC marker refers to.
fn item_of(st: &ViewerState, id: ItemId) -> Option<SpatialItem> {
    let b = &st.history.state().board;
    if b.segments.contains_key(&id) {
        Some(SpatialItem::Segment(id))
    } else if b.vias.contains_key(&id) {
        Some(SpatialItem::Via(id))
    } else {
        b.pads().any(|p| p.id == id).then_some(SpatialItem::Pad(id))
    }
}

/// Buttons for the selected parts or items: turn, flip, undo, lock.
fn actions(ui: &mut Ui, st: &mut ViewerState, time: f64) {
    let parts = st.selected_parts();
    let can_move = st.can_move_parts();
    ui.horizontal_wrapped(|ui| {
        let has = !parts.is_empty() && can_move;
        if ui.add_enabled(has, egui::Button::new("Rotate 90°")).on_hover_text("R").clicked() {
            let alone = ui.input(|i| i.modifiers.alt);
            st.turn_selected(time, false, st.grid_snap.then_some(0.05), alone);
        }
        if ui.add_enabled(has, egui::Button::new("Flip")).on_hover_text("F").clicked() {
            let alone = ui.input(|i| i.modifiers.alt);
            st.turn_selected(time, true, st.grid_snap.then_some(0.05), alone);
        }
        if ui.add_enabled(st.can_undo(), egui::Button::new("Undo")).on_hover_text("Ctrl+Z").clicked() {
            st.undo(time);
        }
        if ui.add_enabled(st.can_redo(), egui::Button::new("Redo")).on_hover_text("Ctrl+Y").clicked() {
            st.redo(time);
        }
        if let Some(locked) = st.targets_locked() {
            let (label, tip) = if locked {
                ("🔓 Unlock", "Let the router and moves change these again")
            } else {
                ("🔒 Lock", "Keep these: the router never rips them up and they can't be moved")
            };
            if ui.add_enabled(st.mode == SourceMode::Embedded || st.bridge_connected(), egui::Button::new(label)).on_hover_text(tip).clicked() {
                st.set_locked(time, !locked);
            }
        }
    });
    if parts.len() > 1 {
        let list: Vec<&str> = parts.iter().map(String::as_str).collect();
        ui.label(RichText::new(format!("{} parts: {}", parts.len(), list.join(", "))).small());
    }
}

/// DRC markers at the cursor, and the Run DRC button (SPEC 11.9).
fn drc_section(ui: &mut Ui, st: &mut ViewerState, time: f64) {
    let markers = st.drc_markers().to_vec();
    let warnings = markers.iter().filter(|m| m.kind.is_warning()).count();
    let title = match (st.history.state().meta.drc.is_some(), warnings) {
        (false, _) => "DRC".to_string(),
        (true, 0) => format!("DRC ({})", markers.len()),
        (true, w) => format!("DRC ({}, {w} warning{})", markers.len() - w, if w == 1 { "" } else { "s" }),
    };
    egui::CollapsingHeader::new(title).id_salt("drc-section").default_open(!markers.is_empty()).show(ui, |ui| {
        let running = st.drc_running();
        let can = st.mode == SourceMode::Embedded || st.bridge_connected();
        if ui.add_enabled(can && !running, egui::Button::new(if running { "Checking…" } else { "Run DRC" })).clicked() {
            st.run_drc(time);
        }
        if st.history.state().meta.drc.is_none() {
            ui.label(RichText::new("No DRC report yet; every route ends with one.").small().weak());
            return;
        }
        if markers.is_empty() {
            ui.label(RichText::new("No violations.").color(Color32::from_rgb(70, 190, 100)));
            return;
        }
        let b = &st.history.state().board;
        let net_of = |id: ItemId| -> String {
            let n = b
                .segments
                .get(&id)
                .map(|s| s.net_id)
                .or_else(|| b.vias.get(&id).map(|v| v.net_id))
                .or_else(|| b.pads().find(|p| p.id == id).map(|p| p.net_id));
            n.and_then(|n| b.net_name(n)).map(|s| s.rsplit('/').next().unwrap_or(s).to_string()).unwrap_or_else(|| "?".into())
        };
        let rows: Vec<String> = markers
            .iter()
            .map(|m| {
                if m.kind == DrcKind::Decoupling {
                    return format!("Decoupling {}", m.detail.as_deref().unwrap_or("?"));
                }
                if m.kind == DrcKind::PartRule {
                    return format!("Part rule {}", m.detail.as_deref().unwrap_or("?"));
                }
                if m.kind == DrcKind::Unconnected {
                    let pad = b.pads().find(|p| p.id == m.a).map_or("?".to_string(), |p| format!("{}.{}", p.footprint_ref, p.pad_number));
                    return format!("Unconnected {} {pad} (plane)", net_of(m.a));
                }
                let kind = match m.kind {
                    DrcKind::Clearance => "Clearance",
                    DrcKind::Edge => "Edge",
                    DrcKind::Unconnected => "Unconnected",
                    DrcKind::Decoupling => "Decoupling",
                    DrcKind::PartRule => "Part rule",
                };
                let other = m.b.map_or_else(|| "edge".to_string(), net_of);
                format!(
                    "{kind} {} {:.3}/{:.3} mm {} ↔ {other}",
                    m.layer.kicad_name().unwrap_or("?"),
                    m.gap_mm,
                    m.required_mm,
                    net_of(m.a)
                )
            })
            .collect();
        let mut clicked = None;
        let mut explain = None;
        let picked = st.selected_drc.as_ref().map(|(m, _)| m.clone());
        egui::ScrollArea::vertical().id_salt("drc-list").max_height(160.0).show_rows(ui, 18.0, rows.len(), |ui, range| {
            for i in range {
                let on = picked.as_ref() == Some(&markers[i]);
                ui.horizontal(|ui| {
                    // Each row explains itself (SPEC 14.2).
                    if ui.small_button("?").on_hover_text("Explain this marker").clicked() {
                        explain = Some(i);
                    }
                    if ui.selectable_label(on, RichText::new(&rows[i]).monospace().size(11.0)).clicked() {
                        clicked = Some(i);
                    }
                });
            }
        });
        if let Some(i) = explain {
            let m = markers[i].clone();
            if picked.as_ref() != Some(&m) {
                let item = item_of(st, m.a);
                st.select_item(item);
                st.focus = Some(Focus { lo: [m.at[0] - 1.0, m.at[1] - 1.0], hi: [m.at[0] + 1.0, m.at[1] + 1.0], keep_zoom: true });
                st.selected_drc = Some((m.clone(), time));
            }
            st.explain(ExplainTarget::Drc(m));
        } else if let Some(i) = clicked {
            let m = &markers[i];
            if picked.as_ref() == Some(m) {
                // A second click lets it go.
                st.selected_drc = None;
            } else {
                let item = item_of(st, m.a);
                st.select_item(item);
                st.focus = Some(Focus { lo: [m.at[0] - 1.0, m.at[1] - 1.0], hi: [m.at[0] + 1.0, m.at[1] + 1.0], keep_zoom: true });
                st.selected_drc = Some((m.clone(), time));
            }
        }
        if let Some((m, _)) = st.selected_drc.clone() {
            explain_ui(ui, st, ExplainTarget::Drc(m), time);
        } else {
            ui.label(RichText::new("Pick a marker to explain it.").small().weak());
        }
    });
}

/// Pending placement suggestions (SPEC 11.10).
fn suggestions_section(ui: &mut Ui, st: &mut ViewerState, time: f64) {
    let pending = st.pending_suggestions();
    if pending.is_empty() {
        return;
    }
    egui::CollapsingHeader::new(format!("Suggestions ({})", pending.len())).id_salt("suggestions").default_open(true).show(ui, |ui| {
        let can = st.can_move_parts();
        ui.horizontal(|ui| {
            if ui.add_enabled(can, egui::Button::new("Accept all")).clicked() {
                st.resolve_all(time, true);
            }
            if ui.add_enabled(can, egui::Button::new("Reject all")).clicked() {
                st.resolve_all(time, false);
            }
        });
        ui.label(RichText::new("Pick one to see it on the board.").small().weak());
        let shown = st.shown_suggestion().map(|s| s.id);
        for s in pending {
            ui.horizontal_wrapped(|ui| {
                let text = format!("{} → {:.2}, {:.2} {:.0}° {}", s.reference, s.x_mm, s.y_mm, s.rotation_deg, s.layer.kicad_name().unwrap_or("?"));
                let on = shown.as_deref() == Some(s.id.as_str());
                if ui.selectable_label(on, RichText::new(text).monospace().size(11.0)).on_hover_text(&s.reason).clicked() {
                    st.show_suggestion(&s.id);
                }
                if ui.add_enabled(can, egui::Button::new("Accept").small()).clicked() {
                    st.resolve_suggestion(time, &s.id, true);
                }
                if ui.add_enabled(can, egui::Button::new("Reject").small()).clicked() {
                    st.resolve_suggestion(time, &s.id, false);
                }
            });
            ui.label(RichText::new(&s.reason).small().weak());
        }
    });
}

fn inspector(ui: &mut Ui, st: &mut ViewerState) {
    let time = ui.input(|i| i.time);
    actions(ui, st, time);
    airwire_section(ui, st, time);
    inspector_grid(ui, st);
    if let Some(r) = st.selection.footprint.clone().filter(|r| st.history.head().board.footprints.contains_key(r)) {
        explain_ui(ui, st, ExplainTarget::Part(r), time);
    }
    decoupling_section(ui, st);
    crate::rules_panel::part_rules_section(ui, st, time);
    pin_swaps_section(ui, st, time);
    suggestions_section(ui, st, time);
    drc_section(ui, st, time);
}

/// The clicked airwire and its Route button (SPEC 12.1).
fn airwire_section(ui: &mut Ui, st: &mut ViewerState, time: f64) {
    let Some((net, a, b)) = st.selection.airwire else { return };
    let name = st.history.state().board.net_name(net).unwrap_or("?").to_string();
    ui.label(format!(
        "Airwire {name}: ({:.2}, {:.2}) → ({:.2}, {:.2}), {:.2} mm",
        a[0],
        a[1],
        b[0],
        b[1],
        (b[0] - a[0]).hypot(b[1] - a[1])
    ));
    let can = !st.router_running() && (st.mode == SourceMode::Embedded || st.bridge_connected());
    if ui.add_enabled(can, egui::Button::new("Route this connection")).on_hover_text("X; undo removes it again").clicked() {
        st.route_connection(time);
    }
    if st.net_route_failed(net) {
        ui.label(RichText::new("The last route left this net unrouted.").small().color(Color32::from_rgb(230, 150, 70)));
        explain_ui(ui, st, ExplainTarget::Airwire { net, from: a, to: b }, time);
    }
}

/// The first Explain offers the model download (SPEC 14.1); while it
/// loads, a progress bar.
fn download_prompt(ui: &mut Ui, st: &mut ViewerState, target: &ExplainTarget) {
    use crate::assistant::ModelState;
    if let ModelState::Loading { progress, .. } = &st.assistant.state {
        ui.add(egui::ProgressBar::new(*progress as f32).show_percentage().text(format!("Loading {}", st.assistant.info().name)));
        return;
    }
    if !st.assistant.asking || st.assistant.pending.as_ref() != Some(target) {
        return;
    }
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.label(format!(
            "An assistant model can write this answer: {}. It downloads once and runs in this browser, \
             and it only gets the facts code works out for each request.",
            st.assistant.info().describe()
        ));
        ui.horizontal(|ui| {
            if ui.button("Download").clicked() {
                st.assistant.load();
            }
            if ui.button("Not now").on_hover_text("Answers stay fixed text; the Assistant tab can load it later").clicked() {
                st.assistant.not_now();
                st.drop_pending_ask();
            }
        });
    });
}

/// An answer's text in a frame, its part, pad and net names links that
/// select or highlight them; names not on the board are struck through
/// (SPEC 14.2).
fn linked_text(ui: &mut Ui, st: &mut ViewerState, text: &str) {
    use pcb_core::assist::{link_spans, ActionCommand, Link};
    let spans = link_spans(&st.history.head().board, text);
    let mut look: Option<ActionCommand> = None;
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            for (text, link) in &spans {
                match link {
                    Link::Text => {
                        ui.label(text);
                    }
                    Link::Unknown => {
                        ui.label(RichText::new(text).strikethrough().weak()).on_hover_text("No such part on this board");
                    }
                    Link::Part(r) => {
                        if ui.link(text).clicked() {
                            look = Some(ActionCommand::SelectPart { reference: r.clone() });
                        }
                    }
                    Link::Pad(r, n) => {
                        if ui.link(text).clicked() {
                            let b = &st.history.head().board;
                            look = b
                                .pads()
                                .find(|p| p.footprint_ref == *r && p.pad_number == *n)
                                .map(|p| ActionCommand::SelectItem { item: p.id });
                        }
                    }
                    Link::Net(n) => {
                        if ui.link(text).clicked() {
                            look = Some(ActionCommand::HighlightNet { net_name: n.clone() });
                        }
                    }
                }
            }
        });
    });
    if let Some(c) = look {
        st.look(&c);
    }
}

/// Ask the board (SPEC 14.8): the question box, the download offer while
/// a question waits, and the answer with the queries code ran.
fn ask_ui(ui: &mut Ui, st: &mut ViewerState) {
    ui.label(RichText::new("Ask the board").strong());
    let working = st.ask.current.as_ref().is_some_and(|a| a.working());
    let mut go = false;
    ui.horizontal(|ui| {
        let edit = ui.add(
            egui::TextEdit::singleline(&mut st.ask.input)
                .hint_text("What is still unrouted on U205?")
                .desired_width((ui.available_width() - 60.0).max(120.0)),
        );
        go |= edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        go |= ui.add_enabled(!working && !st.ask.input.trim().is_empty(), egui::Button::new("Ask")).clicked();
    });
    if go && !working {
        let q = std::mem::take(&mut st.ask.input);
        st.ask(&q);
    }
    if st.assistant.info().small {
        ui.label(
            RichText::new("This model runs one query per question; a larger model can combine queries and take follow-ups.").small().weak(),
        );
    }
    if st.ask.pending.is_some() && st.assistant.asking {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(format!(
                "Ask the board needs an assistant model: {}. It downloads once and runs in this browser.",
                st.assistant.info().describe()
            ));
            ui.horizontal(|ui| {
                if ui.button("Download").clicked() {
                    st.assistant.load();
                }
                if ui.button("Not now").clicked() {
                    st.assistant.not_now();
                    st.drop_pending_ask();
                }
            });
        });
    }
    // This board's earlier answers (14.2); the showing one is the last kept.
    let current = st.ask_current().cloned();
    let mut earlier = st.ask_history().to_vec();
    if let (Some(a), Some(last)) = (&current, earlier.last()) {
        if !a.working() && last.question == a.question && last.answer == a.text {
            earlier.pop();
        }
    }
    if !earlier.is_empty() {
        egui::CollapsingHeader::new(RichText::new(format!("Earlier on this board ({})", earlier.len())).small())
            .id_salt("ask-earlier")
            .show(ui, |ui| {
                for r in earlier.iter().rev() {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(&r.question).italics());
                        ui.label(RichText::new(format!("by {}", r.by)).small().weak());
                        if st.ask_out_of_date(r.digest) {
                            ui.label(RichText::new("out of date").small().color(Color32::from_rgb(230, 150, 70)))
                                .on_hover_text("The board has changed since this was written");
                        }
                    });
                    linked_text(ui, st, &r.answer);
                    ui.add_space(4.0);
                }
                if current.is_none() && ui.small_button("Forget these answers").clicked() {
                    st.clear_ask();
                }
            });
    }
    let Some(a) = current else { return };
    ui.horizontal(|ui| {
        ui.label(RichText::new(&a.question).italics());
        if !a.by.is_empty() {
            ui.label(RichText::new(format!("by {}", a.by)).small().weak());
        }
        if !a.working() && !a.by.is_empty() && st.ask_out_of_date(a.digest) {
            ui.label(RichText::new("out of date").small().color(Color32::from_rgb(230, 150, 70)))
                .on_hover_text("The board has changed since this was written");
        }
        if ui.small_button("×").on_hover_text("Clear the answer and this board's earlier answers").clicked() {
            st.clear_ask();
        }
    });
    if st.ask.current.is_none() {
        return;
    }
    match &a.stage {
        Some(crate::ask::AskStage::Planning(_)) => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new("choosing queries…").small().weak());
            });
        }
        Some(crate::ask::AskStage::Writing(_)) if a.text.is_empty() => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new("writing…").small().weak());
            });
        }
        _ => {}
    }
    if !a.text.is_empty() {
        linked_text(ui, st, &a.text);
    }
    if !a.outcomes.is_empty() {
        egui::CollapsingHeader::new(RichText::new(format!("{} quer{} by code", a.outcomes.len(), if a.outcomes.len() == 1 { "y" } else { "ies" })).small())
            .id_salt("ask-queries")
            .show(ui, |ui| {
                for o in &a.outcomes {
                    let call = if o.call.names.is_empty() { o.call.query.clone() } else { format!("{}({})", o.call.query, o.call.names.join(", ")) };
                    match (&o.error, &o.result) {
                        (Some(e), _) => {
                            ui.label(RichText::new(format!("{call}: {e}")).small().color(Color32::from_rgb(230, 150, 70)));
                        }
                        (None, Some(v)) => {
                            ui.label(RichText::new(call).small().monospace()).on_hover_text(serde_json::to_string_pretty(v).unwrap_or_default());
                        }
                        (None, None) => {}
                    }
                }
            });
    }
}

/// The Explain button for `target`, its answer with clickable names, its
/// action buttons and the Apply/Cancel of a previewed change (SPEC 14.2–14.4).
fn explain_ui(ui: &mut Ui, st: &mut ViewerState, target: ExplainTarget, time: f64) {
    let Some(answer) = st.answer_for(&target).cloned() else {
        if ui.button("Explain").on_hover_text("What is going on here, and what could be done").clicked() {
            st.explain(target);
        }
        return;
    };
    let stale = st.answer_out_of_date(&answer);
    ui.horizontal_wrapped(|ui| {
        if ui.small_button("Explain again").clicked() {
            st.explain(target.clone());
        }
        ui.label(RichText::new(format!("by {}", answer.by)).small().weak());
        // A template answer can still be written by the model, after Not now
        // or a change of model.
        if answer.by == "templates" && answer.job.is_none() && st.assistant.can_load() && !st.assistant.asking {
            let name = st.assistant.info().name;
            if ui.small_button(format!("Write with {name}")).on_hover_text(format!("Load {} and have it write this answer", st.assistant.info().describe())).clicked() {
                st.write_with_model(&target);
            }
        }
        if stale {
            ui.label(RichText::new("out of date").small().color(Color32::from_rgb(230, 150, 70)))
                .on_hover_text("The board has changed since this was written");
        }
        if ui.small_button("×").on_hover_text("Close the answer").clicked() {
            st.close_answer(&target);
        }
    });
    if st.answer_for(&target).is_none() {
        return;
    }
    download_prompt(ui, st, &target);
    if answer.job.is_some() && answer.text.is_empty() {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(RichText::new(format!("{} is thinking…", answer.by)).small().weak());
        });
        return;
    }
    linked_text(ui, st, &answer.text);
    if answer.job.is_some() {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(RichText::new("writing…").small().weak());
        });
    }
    let busy = st.preview.as_ref().is_some_and(|p| p.route_running());
    let mut run = None;
    ui.horizontal_wrapped(|ui| {
        for a in &answer.actions {
            let changes = !a.command.is_looking();
            let label = if changes { format!("{}…", a.label) } else { a.label.clone() };
            let tip = if changes { "Shows what would change; Apply makes it" } else { "Looks only; changes nothing" };
            if ui.add_enabled(!stale || !changes, egui::Button::new(label)).on_hover_text(tip).clicked() && !busy {
                run = Some(a.clone());
            }
        }
    });
    if let Some(a) = run {
        st.run_action(time, &a);
    }
    let Some(pv) = st.preview.as_ref().filter(|p| answer.actions.iter().any(|a| a.id == p.action.id)) else { return };
    let summary = pv.summary();
    let running = pv.route_running();
    ui.label(RichText::new(summary).color(Color32::from_rgb(180, 120, 255)));
    ui.horizontal(|ui| {
        if ui.add_enabled(!running, egui::Button::new("Apply")).on_hover_text("Make the change; undo takes it back").clicked() {
            st.apply_preview(time);
        }
        if ui.button("Cancel").clicked() {
            st.cancel_preview();
        }
    });
}

/// The selected part's rail pads and their nearest caps, then its
/// companions; for a cap, its owner, pin and distance (SPEC 13.3).
fn decoupling_section(ui: &mut Ui, st: &mut ViewerState) {
    use pcb_core::placement;
    let Some(r) = st.selection.footprint.clone() else { return };
    let map = st.companion_map().clone();
    let limit = st.router.decap_max_mm;
    let b = &st.history.state().board;
    let Some(fp) = b.footprints.get(&r) else { return };
    let caps = placement::decoupling_caps(b);
    let is_cap = caps.iter().any(|(c, _)| c.reference == r);
    let rails = placement::rail_nets(b);
    let rail_pads: Vec<_> = fp.pads.iter().filter(|p| rails.contains(&p.net_id)).collect();
    if !is_cap && (fp.pads.len() < 3 || rail_pads.is_empty()) {
        return;
    }
    let net = |n: NetId| b.net_name(n).map_or("?".to_string(), |s| s.rsplit('/').next().unwrap_or(s).to_string());
    let mut lines: Vec<(String, bool)> = Vec::new();
    if let Some(l) = is_cap.then(|| map.link(&r)).flatten() {
        lines.push(match (&l.owner, &l.pin, l.distance_mm) {
            (Some(o), Some(p), Some(d)) => (format!("{} for {o}.{p} at {d:.1} mm", net(l.rail)), d > limit),
            (Some(o), _, _) => (format!("{} for {o}", net(l.rail)), false),
            _ => (format!("{}: no owner", net(l.rail)), true),
        });
    } else {
        for p in &rail_pads {
            let near = caps
                .iter()
                .filter(|(_, cp)| cp.net_id == p.net_id)
                .map(|(c, cp)| (c.reference.as_str(), pcb_core::geometry::dist(cp.position, p.position)))
                .min_by(|x, y| x.1.total_cmp(&y.1));
            lines.push(match near {
                Some((c, d)) => (format!("pad {} {}: {c} at {d:.1} mm", p.pad_number, net(p.net_id)), d > limit),
                None => (format!("pad {} {}: no cap", p.pad_number, net(p.net_id)), true),
            });
        }
        if let Some(cs) = map.of_owner.get(&r) {
            lines.push((format!("Companions: {}", cs.join(", ")), false));
        }
    }
    let title = if is_cap { "Decoupling (cap)" } else { "Decoupling" };
    let mut limit_edit = limit;
    egui::CollapsingHeader::new(title).id_salt("decoupling").default_open(false).show(ui, |ui| {
        for (text, far) in &lines {
            let t = RichText::new(text).monospace().size(11.0);
            ui.label(if *far { t.color(Color32::from_rgb(230, 80, 70)) } else { t });
        }
        ui.horizontal(|ui| {
            ui.label("Cap within");
            ui.add(egui::DragValue::new(&mut limit_edit).range(0.5..=50.0).speed(0.1).suffix(" mm"))
                .on_hover_text("A rail pin needs a decoupling cap this close; DRC flags the rest");
        });
    });
    st.router.decap_max_mm = limit_edit;
}

/// The selected part's pin swap group and suggestions (SPEC 12.3).
fn pin_swaps_section(ui: &mut Ui, st: &mut ViewerState, time: f64) {
    let Some(r) = st.selection.footprint.clone() else { return };
    if !st.history.state().board.footprints.contains_key(&r) {
        return;
    }
    egui::CollapsingHeader::new("Pin swaps").id_salt("pin-swaps").default_open(false).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label("Swappable pads");
            ui.add(egui::TextEdit::singleline(&mut st.swap_group(&r).pads).hint_text("2-9, 11, GPIO*").desired_width(140.0))
                .on_hover_text("Pad numbers, ranges and pin-function globs firmware can reassign");
        });
        ui.horizontal(|ui| {
            if ui.button("Suggest swaps").clicked() {
                st.suggest_swaps(time, &r);
            }
            let has = st.pin_swaps.as_ref().is_some_and(|(p, s)| *p == r && !s.is_empty());
            if ui.add_enabled(has, egui::Button::new("Copy list")).clicked() {
                ui.ctx().copy_text(st.swap_list_text());
            }
            if st.pin_swaps.is_some() && ui.button("Clear").clicked() {
                st.pin_swaps = None;
            }
        });
        let Some((p, swaps)) = &st.pin_swaps else { return };
        if *p != r {
            return;
        }
        if swaps.is_empty() {
            ui.label(RichText::new("No swap shortens the wiring.").weak());
            return;
        }
        let b = &st.history.state().board;
        let net = |n: NetId| b.net_name(n).filter(|s| !s.is_empty()).map_or("(no net)".to_string(), |s| s.rsplit('/').next().unwrap_or(s).to_string());
        for s in swaps {
            ui.label(
                RichText::new(format!(
                    "pad {} ⇄ pad {}: {} ⇄ {}  −{:.1} mm, −{} crossings",
                    s.pad_a,
                    s.pad_b,
                    net(s.net_a),
                    net(s.net_b),
                    s.wire_gain_mm,
                    s.crossing_gain
                ))
                .monospace()
                .size(11.0),
            );
        }
        ui.label(RichText::new("Nothing changes on the board: make these in the schematic and the firmware pin map.").small().weak());
    });
}

// ---------------------------------------------------------------------------
// Lengths (SPEC 12.4)

pub fn lengths(ui: &mut Ui, st: &mut ViewerState) {
    let sort_id = ui.id().with("lengths-sort");
    let (col, desc): (u8, bool) = ui.data(|d| d.get_temp(sort_id)).unwrap_or((0, false));
    ui.horizontal(|ui| {
        ui.add(egui::TextEdit::singleline(&mut st.lengths_filter).hint_text("Filter nets").desired_width(160.0));
    });
    let filter = st.lengths_filter.to_lowercase();
    let mut rows = st.length_rows();

    egui::CollapsingHeader::new(format!("Length groups ({})", st.length_groups.len())).id_salt("length-groups").default_open(true).show(ui, |ui| {
        let mut remove = None;
        egui::Grid::new("length-groups-grid").num_columns(6).spacing([6.0, 3.0]).striped(true).show(ui, |ui| {
            for h in ["Name", "Nets", "Max skew", "Shortest", "Longest", ""] {
                ui.label(RichText::new(h).small().weak());
            }
            ui.end_row();
            for (i, g) in st.length_groups.iter_mut().enumerate() {
                ui.add(egui::TextEdit::singleline(&mut g.name).desired_width(70.0));
                ui.add(egui::TextEdit::singleline(&mut g.pattern).hint_text("/D*, /A?").desired_width(110.0))
                    .on_hover_text("Comma-separated net-name globs");
                ui.horizontal(|ui| {
                    let mut on = g.max_skew_mm.is_some();
                    let mut v = g.max_skew_mm.unwrap_or(1.0);
                    ui.checkbox(&mut on, "");
                    ui.add_enabled(on, egui::DragValue::new(&mut v).speed(0.05).range(0.0..=1000.0).suffix(" mm"));
                    g.max_skew_mm = on.then_some(v);
                });
                let routed: Vec<f64> = rows.iter().filter(|r| g.matches(&r.name) && r.routed_mm > 0.0).map(|r| r.routed_mm).collect();
                let n = rows.iter().filter(|r| g.matches(&r.name)).count();
                if routed.is_empty() {
                    ui.label(format!("{n} nets"));
                    ui.label("—");
                } else {
                    let lo = routed.iter().copied().fold(f64::INFINITY, f64::min);
                    let hi = routed.iter().copied().fold(0.0, f64::max);
                    let skew = hi - lo;
                    let over = g.max_skew_mm.is_some_and(|m| skew > m);
                    ui.label(format!("{n} nets, {lo:.2} mm"));
                    let text = RichText::new(format!("{hi:.2} mm (skew {skew:.2})"));
                    ui.label(if over { text.color(Color32::from_rgb(240, 90, 90)) } else { text });
                }
                if ui.small_button("×").clicked() {
                    remove = Some(i);
                }
                ui.end_row();
            }
        });
        if let Some(i) = remove {
            st.length_groups.remove(i);
        }
        if ui.button("Add group").clicked() {
            let n = st.length_groups.len() + 1;
            st.length_groups.push(crate::finish::LengthGroup { name: format!("Group {n}"), ..Default::default() });
        }
    });

    rows.retain(|r| filter.is_empty() || r.name.to_lowercase().contains(&filter));
    rows.sort_by(|a, b| {
        let o = match col {
            1 => a.routed_mm.total_cmp(&b.routed_mm),
            2 => a.vias.cmp(&b.vias),
            3 => a.unrouted_mm.total_cmp(&b.unrouted_mm),
            _ => a.name.cmp(&b.name),
        };
        if desc { o.reverse() } else { o }
    });
    let mut new_sort = None;
    let mut clicked = None;
    egui::ScrollArea::vertical().id_salt("lengths-list").auto_shrink([false, false]).show(ui, |ui| {
        egui::Grid::new("lengths-grid").num_columns(4).striped(true).spacing([12.0, 2.0]).show(ui, |ui| {
            for (i, h) in ["Net", "Routed", "Vias", "Unrouted"].iter().enumerate() {
                let mark = if col as usize == i { if desc { " ▼" } else { " ▲" } } else { "" };
                if ui.add(egui::Button::new(RichText::new(format!("{h}{mark}")).small().strong()).frame(false)).clicked() {
                    new_sort = Some((i as u8, col as usize == i && !desc));
                }
            }
            ui.end_row();
            for r in &rows {
                let short = r.name.rsplit('/').next().unwrap_or(&r.name);
                if ui.selectable_label(st.selection.net == Some(r.net), short).on_hover_text(&r.name).clicked() {
                    clicked = Some(r.net);
                }
                ui.label(RichText::new(format!("{:.2} mm", r.routed_mm)).monospace());
                ui.label(RichText::new(r.vias.to_string()).monospace());
                let un = RichText::new(if r.unrouted_mm > 0.0 { format!("{:.2} mm", r.unrouted_mm) } else { "—".into() }).monospace();
                ui.label(if r.unrouted_mm > 0.0 { un.color(Color32::from_rgb(230, 170, 40)) } else { un.weak() });
                ui.end_row();
            }
        });
    });
    if let Some(s) = new_sort {
        ui.data_mut(|d| d.insert_temp(sort_id, s));
    }
    if let Some(n) = clicked {
        st.selection = crate::state::Selection { net: Some(n), ..Default::default() };
    }
}

fn inspector_grid(ui: &mut Ui, st: &mut ViewerState) {
    let state = st.history.state();
    let b = &state.board;
    let net_name = |n: NetId| b.net_name(n).filter(|s| !s.is_empty()).unwrap_or("(no net)").to_string();
    let sel = st.selection.clone();
    let mut any = false;
    egui::Grid::new("inspector").num_columns(2).striped(true).show(ui, |ui| {
        if let Some(id) = &sel.annotation {
            if let Some(a) = state.meta.annotations.get(id) {
                any = true;
                kv(ui, "Annotation", a.id.clone());
                kv(ui, "Severity", format!("{:?}", a.severity));
                kv(ui, "Text", a.text.clone());
                kv(ui, "At", format!("{:.3}, {:.3} mm", a.x_mm, a.y_mm));
                kv(ui, "Seq", a.seq.to_string());
            }
        }
        if let Some(r) = &sel.footprint {
            if let Some(fp) = b.footprints.get(r) {
                any = true;
                kv(ui, "Footprint", fp.reference.clone());
                kv(ui, "Value", fp.value.clone());
                kv(ui, "Position", format!("{:.3}, {:.3} mm", fp.position[0], fp.position[1]));
                kv(ui, "Rotation", format!("{}°", fp.rotation_deg));
                kv(ui, "Side", fp.layer.kicad_name().unwrap_or("?"));
                kv(ui, "Pads", fp.pads.len().to_string());
                if fp.locked {
                    kv(ui, "Locked", "yes");
                }
                if let Some(s) = state.meta.footprint_seq.get(r) {
                    kv(ui, "Changed at", format!("#{s}"));
                }
            }
        }
        match sel.item {
            Some(SpatialItem::Segment(id)) => {
                if let Some(s) = b.segments.get(&id) {
                    any = true;
                    kv(ui, "Track", format!("{id:016x}"));
                    kv(ui, "Net", net_name(s.net_id));
                    kv(ui, "Layer", s.layer.kicad_name().unwrap_or("?"));
                    kv(ui, "Width", format!("{:.3} mm", s.width_mm));
                    kv(ui, "Start", format!("{:.3}, {:.3}", s.start[0], s.start[1]));
                    kv(ui, "End", format!("{:.3}, {:.3}", s.end[0], s.end[1]));
                    kv(ui, "Length", format!("{:.3} mm", (s.end[0] - s.start[0]).hypot(s.end[1] - s.start[1])));
                    if s.locked {
                        kv(ui, "Locked", "yes");
                    }
                    if let Some(u) = &s.kicad_uuid {
                        kv(ui, "KiCad UUID", u.clone());
                    }
                    if let Some(seq) = state.meta.segment_seq.get(&id) {
                        kv(ui, "Created at", format!("#{seq}"));
                    }
                }
            }
            Some(SpatialItem::Via(id)) => {
                if let Some(v) = b.vias.get(&id) {
                    any = true;
                    kv(ui, "Via", format!("{id:016x}"));
                    kv(ui, "Net", net_name(v.net_id));
                    kv(ui, "Position", format!("{:.3}, {:.3} mm", v.position[0], v.position[1]));
                    kv(ui, "Diameter", format!("{:.3} mm", v.diameter_mm));
                    kv(ui, "Drill", format!("{:.3} mm", v.drill_mm));
                    kv(ui, "Layers", format!(
                        "{} – {}",
                        v.start_layer.kicad_name().unwrap_or("?"),
                        v.end_layer.kicad_name().unwrap_or("?")
                    ));
                    if let Some(seq) = state.meta.via_seq.get(&id) {
                        kv(ui, "Created at", format!("#{seq}"));
                    }
                }
            }
            Some(SpatialItem::Pad(id)) => {
                if let Some(p) = st.history.index().find_pad(b, id) {
                    any = true;
                    kv(ui, "Pad", format!("{}.{}", p.footprint_ref, p.pad_number));
                    kv(ui, "Net", net_name(p.net_id));
                    kv(ui, "Shape", format!("{:?}", p.shape));
                    kv(ui, "Size", format!("{:.3} × {:.3} mm", p.size_mm[0], p.size_mm[1]));
                    kv(ui, "Rotation", format!("{}°", p.rotation_deg));
                }
            }
            None => {
                if let Some(n) = sel.net {
                    any = true;
                    kv(ui, "Net", net_name(n));
                }
            }
        }
    });
    if !any {
        ui.label(RichText::new("Click a track, via, pad, net or annotation.").weak());
    }
}

// ---------------------------------------------------------------------------
// Timeline & Agent Log

pub fn timeline_and_log(ui: &mut Ui, st: &mut ViewerState) {
    let latest = st.history.latest_seq();
    let first = st.history.first_seq().max(1);
    ui.horizontal(|ui| {
        if ui.button("⏮").on_hover_text("Step back one event").clicked() {
            st.follow_live = false;
            st.history.step_back();
            st.log_scroll_to_cursor = true;
        }
        if ui.button("⏭").on_hover_text("Step forward one event").clicked() {
            st.history.step_forward();
            st.follow_live = st.history.is_following();
            st.log_scroll_to_cursor = true;
        }
        let mut follow = st.follow_live;
        if ui.toggle_value(&mut follow, "Live").changed() {
            st.follow_live = follow;
            if follow {
                st.history.follow_live();
            }
        }
        ui.label(
            RichText::new(format!("#{} / #{}", st.history.cursor_seq, latest)).monospace(),
        );
        if let Some(e) = st.history.event(st.history.cursor_seq) {
            ui.label(RichText::new(e.event.summary()).weak());
        }
    });

    scrubber(ui, st, first, latest);
    ui.separator();

    // Event log: every event, plus local notices at the end.
    let n = st.history.events.len();
    let notices = st.notices.len();
    let row_h = 16.0;
    let cursor_row = st
        .history
        .events
        .partition_point(|e| e.seq <= st.history.cursor_seq)
        .saturating_sub(1);
    let mut area = egui::ScrollArea::vertical()
        .id_salt("event-log")
        .auto_shrink([false, false])
        .stick_to_bottom(st.follow_live);
    if st.log_scroll_to_cursor {
        area = area.vertical_scroll_offset((cursor_row as f32 * (row_h + ui.spacing().item_spacing.y) - 60.0).max(0.0));
        st.log_scroll_to_cursor = false;
    }
    let mut seek_to = None;
    area.show_rows(ui, row_h, n + notices, |ui, range| {
        for i in range {
            if i < n {
                let e = &st.history.events[i];
                let current = e.seq == st.history.cursor_seq;
                let color = match &e.event {
                    BoardEvent::AnnotationAdded { severity, .. } => theme::severity_color(*severity),
                    BoardEvent::StageStarted { .. } | BoardEvent::StageCompleted { .. } => Color32::from_rgb(150, 200, 255),
                    BoardEvent::BoardLoaded(_) => Color32::from_rgb(200, 160, 255),
                    _ => ui.visuals().text_color(),
                };
                let text = RichText::new(format!("[{}] [{:?}] {}", e.seq, e.source, e.event.summary()))
                    .monospace()
                    .size(11.0)
                    .color(color);
                if ui.selectable_label(current, text).clicked() {
                    seek_to = Some(e.seq);
                }
            } else {
                let nt = &st.notices[i - n];
                let color = if nt.error { Color32::from_rgb(255, 110, 110) } else { Color32::GRAY };
                ui.label(RichText::new(format!("[{:.1}s] [viewer] {}", nt.time, nt.text)).monospace().size(11.0).color(color));
            }
        }
    });
    if let Some(s) = seek_to {
        st.seek(s);
    }
}

fn scrubber(ui: &mut Ui, st: &mut ViewerState, first: u64, latest: u64) {
    let height = 30.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click_and_drag());
    let p = ui.painter_at(rect);
    p.rect_filled(rect, CornerRadius::same(3), ui.visuals().extreme_bg_color);
    let track = rect.shrink2(vec2(8.0, 8.0));
    p.line_segment([track.left_center(), track.right_center()], Stroke::new(2.0, Color32::from_gray(90)));
    if latest == 0 {
        return;
    }
    let span = (latest - first).max(1) as f32;
    let x_of = |seq: u64| track.left() + (seq.saturating_sub(first) as f32 / span) * track.width();
    for (seq, kind) in st.history.timeline_markers() {
        let (color, h) = match kind {
            "StageStarted" => (Color32::from_rgb(90, 200, 120), 1.0),
            "StageCompleted" => (Color32::from_rgb(230, 90, 90), 1.0),
            "BoardLoaded" => (Color32::from_rgb(200, 160, 255), 1.0),
            _ => (Color32::from_rgb(230, 190, 60), 0.6),
        };
        let x = x_of(seq);
        let half = rect.height() / 2.0 * h;
        p.line_segment(
            [egui::pos2(x, rect.center().y - half + 2.0), egui::pos2(x, rect.center().y + half - 2.0)],
            Stroke::new(1.5, color),
        );
    }
    if let Some(base) = st.diff_base() {
        let x = x_of(base);
        p.rect_filled(
            egui::Rect::from_x_y_ranges(x..=track.right(), track.y_range()),
            CornerRadius::ZERO,
            theme::alpha(theme::GLOW, 0.12),
        );
    }
    let cx = x_of(st.history.cursor_seq.max(first));
    p.circle_filled(egui::pos2(cx, track.center().y), 6.0, ui.visuals().selection.bg_fill);
    p.circle_stroke(egui::pos2(cx, track.center().y), 6.0, Stroke::new(1.0, Color32::WHITE));
    p.text(
        rect.right_top() + vec2(-4.0, 2.0),
        Align2::RIGHT_TOP,
        format!("{latest}"),
        FontId::monospace(9.0),
        Color32::GRAY,
    );
    if (resp.dragged() || resp.clicked()) && latest > 0 {
        if let Some(pos) = resp.interact_pointer_pos() {
            let t = ((pos.x - track.left()) / track.width()).clamp(0.0, 1.0);
            let seq = first + (t * span).round() as u64;
            st.seek(seq);
            st.log_scroll_to_cursor = true;
        }
    }
    resp.on_hover_text("Drag to scrub. Green: stage start, red: stage end, amber: footprint moves.");
}

// ---------------------------------------------------------------------------
// Assistant (SPEC 14.1, 14.2)

/// The model list, its download and the device test.
pub fn assistant(ui: &mut Ui, st: &mut ViewerState) {
    use crate::assistant::ModelState;
    use pcb_core::assistant::MODELS;
    let time = ui.input(|i| i.time);
    egui::ScrollArea::vertical().id_salt("assistant").show(ui, |ui| {
        ask_ui(ui, st);
        ui.separator();
        crate::place::place_section(ui, st);
        ui.separator();
        crate::rules_panel::tables_section(ui, st);
        ui.separator();
        let status = match &st.assistant.state {
            ModelState::NotLoaded => "No model loaded: Explain answers from templates.".to_string(),
            ModelState::Unavailable(why) => format!("No model here ({why}): Explain answers from templates."),
            ModelState::Loading { text, .. } => format!("Loading… {text}"),
            ModelState::Ready { model_id, load_ms } if *model_id == st.assistant.model_id => {
                let name = pcb_core::assistant::model(model_id).map_or(model_id.as_str(), |m| m.name);
                format!("{name} is loaded ({:.1} s): it writes Explain answers.", load_ms / 1000.0)
            }
            ModelState::Ready { model_id, .. } => {
                let name = pcb_core::assistant::model(model_id).map_or(model_id.as_str(), |m| m.name);
                format!(
                    "{name} is loaded, but {} is chosen: load it to have it write answers. Until then, Explain answers from templates.",
                    st.assistant.info().name
                )
            }
            ModelState::Failed(e) => format!("The model failed to load: {e}"),
        };
        ui.label(status);
        if let ModelState::Loading { progress, .. } = &st.assistant.state {
            ui.add(egui::ProgressBar::new(*progress as f32).show_percentage());
        }
        let loading = st.assistant.loading();
        let unavailable = matches!(st.assistant.state, ModelState::Unavailable(_));
        ui.add_space(4.0);
        egui::Grid::new("assistant-models").num_columns(3).striped(true).show(ui, |ui| {
            ui.label(RichText::new("Model").strong());
            ui.label(RichText::new("Download").strong());
            ui.label(RichText::new("Names right").strong());
            ui.end_row();
            for m in MODELS {
                let on = st.assistant.model_id == m.id;
                if ui.add_enabled(!loading, egui::RadioButton::new(on, m.name)).on_hover_text(m.note).clicked() {
                    st.assistant.choose(m.id);
                }
                ui.label(format!("{:.1} GB", f64::from(m.size_mb) / 1000.0));
                // From the eval suite (14.10): the share of the expected
                // names each answer mentions, per feature (code picks the
                // buttons); hover for the rest and speed.
                match crate::assistant::eval_report().and_then(|r| r.model(m.id)) {
                    Some(sc) => {
                        let detail: Vec<String> = sc
                            .features
                            .iter()
                            .map(|(k, f)| format!("{k}: buttons {:.0}%, names {:.0}%, {:.1} made-up names per answer, {} failed", f.action * 100.0, f.names * 100.0, f.invented, f.failed))
                            .chain((sc.code_picked > 0).then(|| "Buttons picked by code, as in the viewer".to_string()))
                            .chain(sc.questions.as_ref().map(|q| {
                                format!(
                                    "Ask the board: {} questions, {:.0}% valid plans, right query {:.0}% ({} call(s) a question)",
                                    q.cases,
                                    q.valid * 100.0,
                                    q.intent * 100.0,
                                    q.calls_max
                                )
                            }))
                            .chain(sc.drafts.as_ref().map(|d| {
                                format!(
                                    "Part tables: {} datasheets, {:.0}% of the expected rules drafted ({} of {})",
                                    d.cases,
                                    d.recall * 100.0,
                                    d.found,
                                    d.expected
                                )
                            }))
                            .chain(sc.places.as_ref().map(|p| {
                                format!(
                                    "Placement goals: {} goals, {:.0}% read right; the goal's spot first in {:.0}% (by score alone {:.0}%)",
                                    p.cases,
                                    p.intent * 100.0,
                                    p.hit_rate * 100.0,
                                    p.baseline_rate * 100.0
                                )
                            }))
                            .chain(sc.answer_ms.map(|ms| format!("{:.1} s per answer on the eval machine", ms / 1000.0)))
                            .collect();
                        ui.label(crate::assistant::score_line(sc)).on_hover_text(detail.join("
"));
                    }
                    None => {
                        ui.label(RichText::new("not measured yet").weak());
                    }
                }
                ui.end_row();
            }
            if let Some(r) = crate::assistant::eval_report() {
                ui.label(RichText::new("Templates").weak());
                ui.label("");
                ui.label(RichText::new(crate::assistant::score_line(&r.templates)).weak())
                    .on_hover_text(format!("{} cases from {} as of {}", r.cases, r.board, r.board_as_of));
                ui.end_row();
            }
        });
        ui.horizontal(|ui| {
            let label = if st.assistant.ready() { "Loaded" } else { "Download and load" };
            if ui.add_enabled(!loading && !unavailable && !st.assistant.ready(), egui::Button::new(label)).clicked() {
                st.assistant.load();
            }
            let testing = st.assistant.test.as_ref().is_some_and(|t| t.answer_s.is_none());
            if ui
                .add_enabled(!loading && !unavailable && !testing, egui::Button::new("Test on this device"))
                .on_hover_text("Loads the chosen model and times a fixed answer")
                .clicked()
            {
                st.assistant.start_test(time);
            }
        });
        if let Some(t) = &st.assistant.test {
            ui.label(RichText::new(t.describe()).monospace().size(11.0));
        }
        ui.add_space(6.0);
        ui.label(
            RichText::new(
                "The model only sees the facts code works out for each request, never the board file, \
                 and it changes nothing: action buttons preview first and wait for Apply.",
            )
            .small()
            .weak(),
        );
        ui.label(RichText::new("Ask the board, reading a placement goal and drafting part tables need the assistant model.").small().weak());
    });
}
