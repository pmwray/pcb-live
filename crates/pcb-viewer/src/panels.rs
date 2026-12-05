//! The side and bottom dock panels (SPEC 5.1).

use egui::{vec2, Align2, Color32, CornerRadius, FontId, RichText, Sense, Stroke, Ui};
use pcb_core::{BoardEvent, LayerId, NetId, SpatialItem};

use crate::state::{NetStatus, SourceMode, ViewerState};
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
// Router & Inspector

pub fn router_and_inspector(ui: &mut Ui, st: &mut ViewerState) {
    let time = ui.input(|i| i.time);
    ui.heading("Router");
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
    });
    if embedded && cfg!(target_arch = "wasm32") {
        let (done, total) = st.demo.progress();
        ui.add(egui::ProgressBar::new(done as f32 / total.max(1) as f32).text(format!(
            "Scripted demo: {done}/{total} events{}",
            if st.demo.finished() { " (done)" } else { "" }
        )));
        ui.label(RichText::new("The web build plays a recorded route; the live router runs natively or through pcb-bridge.").small().weak());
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

    ui.separator();
    ui.heading("Inspector");
    inspector(ui, st);
}

fn kv(ui: &mut Ui, k: &str, v: impl Into<String>) {
    ui.label(RichText::new(k).weak());
    ui.label(v.into());
    ui.end_row();
}

fn inspector(ui: &mut Ui, st: &mut ViewerState) {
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
