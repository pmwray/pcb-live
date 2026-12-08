//! The PCB canvas: toolbar, culled layer-ordered painting, zoom/pan,
//! selection and hover tooltips (SPEC 5.1), and the placement tools of
//! SPEC 11.

use egui::{
    pos2, vec2, Align2, Color32, CornerRadius, FontId, Key, Modifiers, PointerButton, Pos2, Rect, Sense,
    Shape, Stroke, StrokeKind, Ui,
};
use pcb_core::placement::PlacementIssue;
use pcb_core::transform::local_to_board;
use pcb_core::{DrcKind, LayerId, NetId, Pad, PadShape, SpatialItem, TrackSegment, Via};

use crate::state::{footprint_box, DiffMode, SourceMode, ViewerState};
use crate::theme;

/// Board <-> screen mapping for one frame. In bottom view x is mirrored
/// about the view centre (SPEC 11.12).
#[derive(Clone, Copy)]
struct View {
    rect: Rect,
    center: [f64; 2],
    zoom: f32,
    mirror: bool,
}

impl View {
    fn sx(&self) -> f32 {
        if self.mirror { -1.0 } else { 1.0 }
    }

    fn screen_of(&self, p: [f64; 2]) -> Pos2 {
        let c = self.rect.center();
        pos2(
            c.x + self.sx() * ((p[0] - self.center[0]) as f32) * self.zoom,
            c.y + ((p[1] - self.center[1]) as f32) * self.zoom,
        )
    }

    fn board_of(&self, s: Pos2) -> [f64; 2] {
        let c = self.rect.center();
        [
            self.center[0] + (self.sx() * (s.x - c.x) / self.zoom) as f64,
            self.center[1] + ((s.y - c.y) / self.zoom) as f64,
        ]
    }

    /// Board-space box of the canvas, min then max.
    fn visible(&self) -> ([f64; 2], [f64; 2]) {
        let a = self.board_of(self.rect.min);
        let b = self.board_of(self.rect.max);
        ([a[0].min(b[0]), a[1].min(b[1])], [a[0].max(b[0]), a[1].max(b[1])])
    }

    fn len(&self, mm: f64) -> f32 {
        mm as f32 * self.zoom
    }
}

const MIN_ZOOM: f32 = 0.5;
const MAX_ZOOM: f32 = 2000.0;
const WAVEFRONT_FADE_S: f64 = 0.3;
const DRC_RED: Color32 = Color32::from_rgb(255, 60, 60);
const SUGGESTION: Color32 = Color32::from_rgb(180, 120, 255);
const GHOST_BAD: Color32 = Color32::from_rgb(255, 80, 80);
const BETTER: Color32 = Color32::from_rgb(90, 210, 120);
const WORSE: Color32 = Color32::from_rgb(240, 90, 90);
const UNCONNECTED: Color32 = Color32::from_rgb(255, 150, 40);
/// Decoupling warnings: yellow rings (SPEC 13.3).
const DECOUPLING: Color32 = Color32::from_rgb(240, 220, 50);
/// Part-table misses (SPEC 14.8a).
const PART_RULE: Color32 = Color32::from_rgb(90, 200, 250);
const SWAP: Color32 = Color32::from_rgb(0, 220, 255);
const MEASURE: Color32 = Color32::from_rgb(255, 230, 120);

/// What a primary-button drag on the canvas is doing.
#[derive(Clone, Copy, PartialEq)]
enum DragKind {
    Pan,
    Box,
}

pub fn show(ui: &mut Ui, st: &mut ViewerState) {
    toolbar(ui, st);
    ui.separator();
    let (response, painter) = ui.allocate_painter(ui.available_size(), Sense::click_and_drag());
    let rect = response.rect;
    if rect.width() < 2.0 || rect.height() < 2.0 {
        return;
    }
    let time = ui.input(|i| i.time);

    if st.camera.fit_pending {
        fit(st, rect);
    }
    if let Some(f) = st.focus.take() {
        focus(st, rect, f);
    }
    shortcuts(ui, st, time);

    // ----- navigation ------------------------------------------------------
    let mirror = st.bottom_view;
    let sx = if mirror { -1.0 } else { 1.0 };
    let space = ui.input(|i| i.key_down(Key::Space));
    if response.hovered() || response.contains_pointer() {
        let (scroll, zoom_delta, hover, touch) =
            ui.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta(), i.pointer.hover_pos(), i.multi_touch()));
        let factor = (scroll * 0.0015).exp() * zoom_delta;
        // Pinch zooms about the pinch centre, the wheel about the pointer.
        let anchor_at = touch.map(|t| t.center_pos).or(hover);
        if (factor - 1.0).abs() > 1e-4 {
            if let Some(h) = anchor_at {
                let view = View { rect, center: st.camera.center, zoom: st.camera.zoom, mirror };
                let anchor = view.board_of(h);
                let z = (st.camera.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
                let c = rect.center();
                st.camera.zoom = z;
                st.camera.center = [
                    anchor[0] - (sx * (h.x - c.x) / z) as f64,
                    anchor[1] - ((h.y - c.y) / z) as f64,
                ];
            }
        }
    }
    let view0 = View { rect, center: st.camera.center, zoom: st.camera.zoom, mirror };
    let tol = (5.0 / view0.zoom) as f64;
    let drag_id = response.id.with("drag-kind");
    let shift = ui.input(|i| i.modifiers.shift);
    // A primary drag that grabs no part pans, or with Shift draws a box.
    if response.drag_started_by(PointerButton::Primary) && !space {
        let origin = ui.input(|i| i.pointer.press_origin()).map(|o| view0.board_of(o));
        let grabs = origin.is_some_and(|b| st.can_move_parts() && grabbable_footprint(st, b, tol).is_some());
        let kind = if shift {
            st.box_start = origin;
            Some(DragKind::Box)
        } else if grabs {
            None
        } else {
            Some(DragKind::Pan)
        };
        ui.data_mut(|d| d.insert_temp(drag_id, kind));
    }
    let kind: Option<DragKind> = ui.data(|d| d.get_temp(drag_id)).flatten();
    let panning = response.dragged_by(PointerButton::Middle)
        || (space && response.dragged_by(PointerButton::Primary))
        || (kind == Some(DragKind::Pan) && response.dragged_by(PointerButton::Primary));
    if panning {
        let d = response.drag_delta();
        st.camera.center[0] -= (sx * d.x / st.camera.zoom) as f64;
        st.camera.center[1] -= (d.y / st.camera.zoom) as f64;
    }
    let view = View {
        rect,
        center: st.camera.center,
        zoom: st.camera.zoom,
        mirror,
    };

    if kind.is_none() {
        move_gesture(ui, &response, &view, st, space, time);
    } else if st.drag.is_some() {
        st.drag = None;
    }

    // Box selection.
    let mut box_rect = None;
    if kind == Some(DragKind::Box) {
        if let (Some(a), Some(h)) = (st.box_start, ui.input(|i| i.pointer.interact_pos())) {
            let b = view.board_of(h);
            box_rect = Some(Rect::from_two_pos(view.screen_of(a), h));
            if response.drag_stopped() || !ui.input(|i| i.pointer.primary_down()) {
                let lo = [a[0].min(b[0]), a[1].min(b[1])];
                let hi = [a[0].max(b[0]), a[1].max(b[1])];
                st.select_box(lo, hi, shift);
                st.box_start = None;
                box_rect = None;
            }
        }
    }
    if response.drag_stopped() || !ui.input(|i| i.pointer.any_down()) {
        ui.data_mut(|d| d.remove::<Option<DragKind>>(drag_id));
    }

    // ----- paint -----------------------------------------------------------
    let painter = painter.with_clip_rect(rect);
    painter.rect_filled(rect, CornerRadius::ZERO, theme::CANVAS_BG);
    paint_outline_and_grid(&painter, &view, st);
    {
        let h = &st.history;
        st.zone_cache.update(h.state().meta.zones_seq, &h.state().board);
    }
    paint_copper(&painter, &view, st);
    paint_footprint_drawings(&painter, &view, st);
    paint_references(&painter, &view, st);
    paint_keepouts(&painter, &view, st);
    paint_locks(&painter, &view, st);
    paint_ratsnest(&painter, &view, st);
    let fading = paint_wavefront(&painter, &view, st, time);
    paint_suggestions(&painter, &view, st);
    paint_preview(&painter, &view, st);
    paint_pin_swaps(&painter, &view, st);
    let badges = paint_annotations(&painter, &view, st);
    let pulsing = paint_drc(&painter, &view, st, time);
    paint_drag(&painter, &view, st);
    paint_score(&painter, &view, st);
    if let Some(r) = box_rect {
        painter.rect_filled(r, CornerRadius::ZERO, theme::alpha(theme::HIGHLIGHT, 0.06));
        painter.rect_stroke(r, CornerRadius::ZERO, Stroke::new(1.0, theme::alpha(theme::HIGHLIGHT, 0.7)), StrokeKind::Inside);
    }
    if fading || pulsing {
        ui.ctx().request_repaint();
    }

    // ----- hover and selection ---------------------------------------------
    let hover = response.hover_pos();
    let hovered_item = hover.and_then(|h| {
        let b = &st.history.state().board;
        st.history
            .index()
            .hit_test(b, view.board_of(h), tol, None)
    });
    let hover_net = hovered_item.and_then(|i| st.item_net(i)).filter(|n| *n != 0 && !is_plane_net(st, *n));
    if hover_net != st.hover_net {
        st.hover_net = hover_net;
    }
    let measuring = st.measure.is_some();
    if measuring {
        if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
        }
        if let (true, Some(h)) = (response.clicked() && !space, hover) {
            let mp = measure_point(st, &view, h, hovered_item);
            st.measure_click(mp);
        }
    }
    if response.clicked() && !space && !measuring {
        let badge = hover.and_then(|h| badges.iter().find(|(r, _)| r.contains(h)).map(|(_, id)| id.clone()));
        if let Some(id) = badge {
            st.selection = crate::state::Selection {
                annotation: Some(id),
                ..Default::default()
            };
        } else if shift {
            if let Some(r) = hover.and_then(|h| grabbable_footprint(st, view.board_of(h), tol)) {
                st.toggle_part(&r);
            }
        } else if let Some(r) = hover.and_then(|h| part_body_click(st, view.board_of(h), hovered_item)) {
            st.select_part(&r);
        } else if hovered_item.is_none() {
            // An airwire under the pointer (SPEC 12.1), else nothing.
            let wire = hover.and_then(|h| airwire_at(st, view.board_of(h), tol));
            st.select_item(None);
            if let Some((net, a, b)) = wire {
                st.selection.net = Some(net);
                st.selection.airwire = Some((net, a, b));
            }
        } else {
            st.select_item(hovered_item);
        }
    }
    if measuring {
        let pointer = hover.map(|h| measure_point(st, &view, h, hovered_item).at);
        paint_measure(&painter, &view, st, pointer);
    }
    if let (Some(h), Some(item)) = (hover, hovered_item) {
        if !panning && st.drag.is_none() && kind.is_none() {
            let text = tooltip_text(st, item, view.board_of(h));
            response.on_hover_text_at_pointer(text);
        }
    }

    // ----- cursor readout --------------------------------------------------
    if let Some(h) = hover {
        let mut p = view.board_of(h);
        if st.grid_snap {
            let g = grid_step(view.zoom);
            p = [(p[0] / g).round() * g, (p[1] / g).round() * g];
        }
        let side = if mirror { "   bottom view" } else { "" };
        painter.text(
            rect.left_bottom() + vec2(8.0, -8.0),
            Align2::LEFT_BOTTOM,
            format!("{:.3}, {:.3} mm   zoom {:.1} px/mm{side}", p[0], p[1], view.zoom),
            FontId::monospace(11.0),
            Color32::from_gray(170),
        );
    }
}

/// Plane nets: power-named, or with `PLANE_NET_PADS` pads or more.
fn is_plane_net(st: &ViewerState, n: NetId) -> bool {
    let b = &st.history.state().board;
    b.net_name(n).is_some_and(pcb_core::is_power_net_name)
        || b.pads().filter(|p| p.net_id == n).take(PLANE_NET_PADS).count() >= PLANE_NET_PADS
}

/// Keyboard: undo/redo, bottom view and clearing the selection.
fn shortcuts(ui: &Ui, st: &mut ViewerState, time: f64) {
    if ui.ctx().egui_wants_keyboard_input() {
        return;
    }
    let (redo, undo, bottom, esc, route, measure) = ui.input_mut(|i| {
        let redo = i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z) || i.consume_key(Modifiers::COMMAND, Key::Y);
        let undo = i.consume_key(Modifiers::COMMAND, Key::Z);
        let bottom = i.consume_key(Modifiers::NONE, Key::B);
        let route = i.consume_key(Modifiers::NONE, Key::X);
        let measure = i.consume_key(Modifiers::NONE, Key::M);
        (redo, undo, bottom, i.key_pressed(Key::Escape), route, measure)
    });
    if route && st.selection.airwire.is_some() {
        st.route_connection(time);
    }
    if measure {
        st.toggle_measure();
    }
    if esc && st.measure.is_some() {
        st.measure = None;
        return;
    }
    if redo {
        st.redo(time);
    } else if undo {
        st.undo(time);
    }
    if bottom {
        let on = !st.bottom_view;
        st.set_bottom_view(on);
    }
    if esc && st.drag.is_none() {
        st.selection = Default::default();
    }
}

/// Drag the selected parts (or a part grabbed by a pad); R rotates,
/// F flips, Esc cancels. Releasing publishes the moves and reroutes.
fn move_gesture(ui: &Ui, response: &egui::Response, view: &View, st: &mut ViewerState, space: bool, time: f64) {
    let typing = ui.ctx().egui_wants_keyboard_input();
    let (r_key, f_key, esc) = if typing {
        (false, false, false)
    } else {
        ui.input(|i| (i.key_pressed(Key::R), i.key_pressed(Key::F), i.key_pressed(Key::Escape)))
    };
    let tol = (5.0 / view.zoom) as f64;
    let grid = st.grid_snap.then(|| grid_step(view.zoom));

    if st.drag.is_none() && response.drag_started_by(PointerButton::Primary) && !space && st.can_move_parts() {
        if let Some(origin) = ui.input(|i| i.pointer.press_origin()) {
            let b = view.board_of(origin);
            if let Some(reference) = grabbable_footprint(st, b, tol) {
                if !st.selected_parts().contains(&reference) {
                    st.select_part(&reference);
                }
                // Alt at the start moves the part alone (SPEC 13.2).
                let alone = ui.input(|i| i.modifiers.alt);
                st.begin_drag(&reference, b, grid, alone);
            }
        }
    }

    if st.drag.is_some() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
        if esc || !st.can_move_parts() {
            st.drag = None;
            return;
        }
        if r_key {
            st.rotate_drag();
        }
        if f_key {
            st.flip_drag();
        }
        let pointer = ui.input(|i| i.pointer.interact_pos());
        if let (Some(h), Some(d)) = (pointer, st.drag.as_mut()) {
            let b = view.board_of(h);
            let mut pos = [b[0] + d.grab[0], b[1] + d.grab[1]];
            if let Some(g) = grid {
                pos = [(pos[0] / g).round() * g, (pos[1] / g).round() * g];
            }
            d.drag_to(pos);
        }
        if response.drag_stopped() || !ui.input(|i| i.pointer.primary_down()) {
            st.finish_drag(time);
        }
        return;
    }

    if response.hovered() && st.can_move_parts() {
        if let Some(h) = response.hover_pos() {
            let b = view.board_of(h);
            let over_selected = grabbable_footprint(st, b, tol).is_some_and(|r| st.selected_parts().contains(&r));
            if over_selected && !space {
                ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
            }
        }
        if r_key || f_key {
            let alone = ui.input(|i| i.modifiers.alt);
            st.turn_selected(time, f_key, grid, alone);
        }
    }
}

/// The footprint a press at `b` grabs: the one whose pad is under it, a
/// selected one whose outline box holds `b`, else the part whose body is
/// under it.
fn grabbable_footprint(st: &ViewerState, b: [f64; 2], tol: f64) -> Option<String> {
    let board = &st.history.state().board;
    if let Some(SpatialItem::Pad(id)) = st.history.index().hit_test(board, b, tol, None) {
        return st.history.index().find_pad(board, id).map(|p| p.footprint_ref.clone());
    }
    let inside = |r: &String| {
        board.footprints.get(r).is_some_and(|fp| {
            let (lo, hi) = footprint_box(fp);
            b[0] >= lo[0] && b[0] <= hi[0] && b[1] >= lo[1] && b[1] <= hi[1]
        })
    };
    st.selected_parts().into_iter().find(inside).or_else(|| part_under(st, b))
}

/// The part whose outline box holds `b`: the smallest, preferring the side
/// being viewed (top, or bottom in bottom view), so a small part on top of
/// a big one's box still wins.
fn part_under(st: &ViewerState, b: [f64; 2]) -> Option<String> {
    let board = &st.history.state().board;
    let viewed = if st.bottom_view { LayerId::BCu } else { LayerId::FCu };
    board
        .footprints
        .values()
        .filter_map(|fp| {
            let (lo, hi) = footprint_box(fp);
            let hit = b[0] >= lo[0] && b[0] <= hi[0] && b[1] >= lo[1] && b[1] <= hi[1];
            hit.then(|| ((fp.layer != viewed, (hi[0] - lo[0]) * (hi[1] - lo[1])), fp.reference.clone()))
        })
        .min_by(|a, b| a.0 .0.cmp(&b.0 .0).then(a.0 .1.total_cmp(&b.0 .1)))
        .map(|(_, r)| r)
}

/// What a plain click at `b` selects as a part, if not the copper under it:
/// a pad selects as before; a track or via right under the pointer (not
/// just near it) stays selectable over a part; anywhere else on a part's
/// body selects the part.
fn part_body_click(st: &ViewerState, b: [f64; 2], hovered: Option<SpatialItem>) -> Option<String> {
    if matches!(hovered, Some(SpatialItem::Pad(_))) {
        return None;
    }
    let board = &st.history.state().board;
    if hovered.is_some() && st.history.index().hit_test(board, b, 0.0, None).is_some() {
        return None;
    }
    part_under(st, b)
}

/// Outline and pads of `fp`, as a ghost.
fn paint_ghost(p: &egui::Painter, v: &View, fp: &pcb_core::Footprint, color: Color32, dashed: bool) {
    for g in fp.graphics.iter().filter(|g| !g.layer.is_copper() && g.layer != LayerId::EdgeCuts) {
        let (pts, closed) = g.board_points(fp);
        let mut pts: Vec<Pos2> = pts.into_iter().map(|q| v.screen_of(q)).collect();
        let stroke = Stroke::new(v.len(g.width_mm).max(1.0), theme::alpha(color, 0.5));
        if dashed {
            if closed && !pts.is_empty() {
                pts.push(pts[0]);
            }
            p.extend(Shape::dashed_line(&pts, stroke, 4.0, 3.0));
        } else {
            p.add(if closed { Shape::closed_line(pts, stroke) } else { Shape::line(pts, stroke) });
        }
    }
    for pad in &fp.pads {
        draw_pad(p, v, pad, theme::alpha(color, 0.55), false);
    }
}

/// The dragged parts where they would land, red when a placement check
/// fails, with airwires from their pads to the nearest pad of the same net.
fn paint_drag(p: &egui::Painter, v: &View, st: &ViewerState) {
    let Some(d) = st.drag.as_ref() else { return };
    let ghosts = st.drag_preview();
    if ghosts.is_empty() {
        return;
    }
    let issues = st.placement_issues(&ghosts);
    let board = &st.history.head().board;
    let moving: std::collections::BTreeSet<&str> = ghosts.iter().map(|f| f.reference.as_str()).collect();
    for fp in &ghosts {
        let bad = issues.iter().any(|(r, _)| *r == fp.reference);
        paint_ghost(p, v, fp, if bad { GHOST_BAD } else { theme::HIGHLIGHT }, false);
    }
    // Airwires to the rest of the net, plane nets left out as in the ratsnest.
    let mine: std::collections::BTreeSet<NetId> =
        ghosts.iter().flat_map(|f| &f.pads).map(|q| q.net_id).filter(|n| *n != 0).collect();
    let mut others: std::collections::BTreeMap<NetId, Vec<[f64; 2]>> = Default::default();
    for f in board.footprints.values().filter(|f| !moving.contains(f.reference.as_str())) {
        for q in f.pads.iter().filter(|q| mine.contains(&q.net_id)) {
            others.entry(q.net_id).or_default().push(q.position);
        }
    }
    let stroke = Stroke::new(1.0, theme::alpha(theme::HIGHLIGHT, 0.8));
    for pad in ghosts.iter().flat_map(|f| &f.pads).filter(|q| q.net_id != 0) {
        let Some(list) = others.get(&pad.net_id) else { continue };
        let plane = list.len() >= PLANE_NET_PADS
            || board.net_name(pad.net_id).is_some_and(pcb_core::is_power_net_name);
        if plane && !st.layers.show_plane_ratsnest {
            continue;
        }
        let near = list.iter().min_by(|a, b| {
            pcb_core::geometry::dist(**a, pad.position).total_cmp(&pcb_core::geometry::dist(**b, pad.position))
        });
        if let Some(q) = near {
            p.extend(Shape::dashed_line(&[v.screen_of(pad.position), v.screen_of(*q)], stroke, 5.0, 3.0));
        }
    }
    let Some(fp) = ghosts.iter().find(|f| f.reference == d.grabbed) else { return };
    let (lo, hi) = footprint_box(fp);
    let side = fp.layer.kicad_name().unwrap_or("?");
    let a = v.screen_of([lo[0], lo[1]]);
    let b = v.screen_of([hi[0], hi[1]]);
    // Beside the part, kept inside the canvas.
    let at = pos2(a.x.max(b.x), a.y.min(b.y)) + vec2(6.0, 0.0);
    let at = pos2(at.x.min(v.rect.right() - 260.0).max(v.rect.left() + 4.0), at.y.clamp(v.rect.top() + 4.0, v.rect.bottom() - 40.0));
    let who = if ghosts.len() > 1 { format!("{} (+{})", fp.reference, ghosts.len() - 1) } else { fp.reference.clone() };
    let mut text = format!("{who}  {:.3}, {:.3}  {:.0}°  {side}", fp.position[0], fp.position[1], fp.rotation_deg);
    let bad = !issues.is_empty();
    if bad {
        let all: Vec<PlacementIssue> = issues.iter().flat_map(|(_, i)| i.iter().cloned()).collect();
        let mut dedup: Vec<PlacementIssue> = Vec::new();
        for i in all {
            if !dedup.contains(&i) {
                dedup.push(i);
            }
        }
        text.push('\n');
        text.push_str(&PlacementIssue::describe(&dedup));
    }
    // A warning only: the move still goes through (SPEC 13.3).
    for (cap, owner, d) in st.decoupling_warnings(&ghosts) {
        text.push_str(&format!("\n{cap} {d:.1} mm from {owner}"));
    }
    p.text(at, Align2::LEFT_TOP, text, FontId::monospace(11.0), if bad { GHOST_BAD } else { theme::HIGHLIGHT });
}

/// The shown placement suggestion: a violet dashed ghost, an arrow from the
/// part's current origin and the reason (SPEC 11.10). Only one is drawn, the
/// one picked in a list or the selected part's, so many don't hide the board.
fn paint_suggestions(p: &egui::Painter, v: &View, st: &ViewerState) {
    let board = &st.history.state().board;
    if let Some(s) = st.shown_suggestion() {
        let Some(fp) = board.footprints.get(&s.reference) else { return };
        let ghost = crate::state::placed(fp, [s.x_mm, s.y_mm], s.rotation_deg, s.layer);
        paint_ghost(p, v, &ghost, SUGGESTION, true);
        let from = v.screen_of(fp.position);
        let to = v.screen_of(ghost.position);
        p.arrow(from, to - from, Stroke::new(1.5, SUGGESTION));
        let galley = p.layout(format!("{}: {}", s.reference, s.reason), FontId::proportional(11.0), Color32::WHITE, 260.0);
        let r = Rect::from_min_size(to + vec2(10.0, 8.0), galley.size() + vec2(10.0, 6.0));
        p.rect_filled(r, CornerRadius::same(4), Color32::from_black_alpha(200));
        p.rect_stroke(r, CornerRadius::same(4), Stroke::new(1.0, SUGGESTION), StrokeKind::Inside);
        p.galley(r.min + vec2(5.0, 3.0), galley, Color32::WHITE);
    }
}

/// An action button's preview before Apply (SPEC 14.4): a dry route
/// dashed, moved parts as violet ghosts, ripped copper dimmed.
fn paint_preview(p: &egui::Painter, v: &View, st: &ViewerState) {
    use crate::assist::PreviewKind;
    let Some(pv) = st.preview.as_ref() else { return };
    let board = &st.history.head().board;
    match &pv.kind {
        PreviewKind::Route { segments, vias, .. } => {
            for s in segments {
                let stroke = Stroke::new(v.len(s.width_mm).max(1.5), theme::alpha(SUGGESTION, 0.85));
                p.extend(Shape::dashed_line(&[v.screen_of(s.start), v.screen_of(s.end)], stroke, 6.0, 4.0));
            }
            for via in vias {
                p.circle_stroke(v.screen_of(via.position), v.len(via.diameter_mm / 2.0).max(3.0), Stroke::new(1.5, SUGGESTION));
            }
        }
        PreviewKind::Move { ghosts } => {
            for g in ghosts {
                paint_ghost(p, v, g, SUGGESTION, true);
                if let Some(fp) = board.footprints.get(&g.reference) {
                    let from = v.screen_of(fp.position);
                    let to = v.screen_of(g.position);
                    p.arrow(from, to - from, Stroke::new(1.5, SUGGESTION));
                }
            }
        }
        PreviewKind::Dim { segments, vias } => {
            let dark = Color32::from_black_alpha(190);
            for s in segments.iter().filter_map(|id| board.segments.get(id)) {
                let w = v.len(s.width_mm).max(1.0) + 2.0;
                p.line_segment([v.screen_of(s.start), v.screen_of(s.end)], Stroke::new(w, dark));
            }
            for via in vias.iter().filter_map(|id| board.vias.get(id)) {
                p.circle_filled(v.screen_of(via.position), v.len(via.diameter_mm / 2.0) + 1.0, dark);
            }
        }
        PreviewKind::Note => {}
    }
}

/// DRC markers: a red ring with a cross (SPEC 11.9); a pad cut off from
/// its plane, an orange ring (SPEC 12.7).
/// Each sits on a dark halo so it still reads over red copper; the one
/// picked in the DRC list gets a cyan crosshair and target (`time`
/// drives its opening pulse). Returns whether the pulse is still running.
fn paint_drc(p: &egui::Painter, v: &View, st: &ViewerState, time: f64) -> bool {
    if !st.layers.show_drc {
        return false;
    }
    let halo = Stroke::new(4.5, Color32::from_black_alpha(200));
    let stroke = Stroke::new(1.5, DRC_RED);
    let markers = st.drc_markers();
    for m in markers {
        let c = v.screen_of(m.at);
        if !v.rect.expand(20.0).contains(c) {
            continue;
        }
        if m.kind == DrcKind::Unconnected {
            p.circle_stroke(c, 8.0, Stroke::new(5.0, Color32::from_black_alpha(200)));
            p.circle_stroke(c, 8.0, Stroke::new(2.0, UNCONNECTED));
            continue;
        }
        if m.kind == DrcKind::Decoupling {
            p.circle_stroke(c, 8.0, Stroke::new(5.0, Color32::from_black_alpha(200)));
            p.circle_stroke(c, 8.0, Stroke::new(2.0, DECOUPLING));
            continue;
        }
        if m.kind == DrcKind::PartRule {
            // A part-table miss (SPEC 14.8a): a square, as a datasheet's
            // rule is the part's own.
            let sq = egui::Rect::from_center_size(c, egui::vec2(14.0, 14.0));
            p.rect_stroke(sq, 0.0, Stroke::new(5.0, Color32::from_black_alpha(200)), egui::StrokeKind::Middle);
            p.rect_stroke(sq, 0.0, Stroke::new(2.0, PART_RULE), egui::StrokeKind::Middle);
            continue;
        }
        let r = 7.0;
        let d = r * 0.6;
        for s in [halo, stroke] {
            p.circle_stroke(c, r, s);
            p.line_segment([c + vec2(-d, -d), c + vec2(d, d)], s);
            p.line_segment([c + vec2(-d, d), c + vec2(d, -d)], s);
        }
    }
    let Some((m, since)) = &st.selected_drc else { return false };
    if !markers.contains(m) {
        return false;
    }
    paint_drc_pick(p, v, v.screen_of(m.at), time - since)
}

/// The picked DRC marker: a crosshair across the canvas, a dark disc and
/// a cyan target, and for the first moments rings closing in on it.
fn paint_drc_pick(p: &egui::Painter, v: &View, c: Pos2, age: f64) -> bool {
    const PICK: Color32 = Color32::from_rgb(0, 230, 255);
    const PULSE_S: f64 = 1.2;
    let dark = Color32::from_black_alpha(200);
    let gap = 18.0;
    let r = v.rect;
    let line = |a: Pos2, b: Pos2| {
        p.line_segment([a, b], Stroke::new(3.0, Color32::from_black_alpha(140)));
        p.extend(Shape::dashed_line(&[a, b], Stroke::new(1.0, theme::alpha(PICK, 0.8)), 6.0, 4.0));
    };
    line(pos2(r.left(), c.y), pos2(c.x - gap, c.y));
    line(pos2(c.x + gap, c.y), pos2(r.right(), c.y));
    line(pos2(c.x, r.top()), pos2(c.x, c.y - gap));
    line(pos2(c.x, c.y + gap), pos2(c.x, r.bottom()));

    p.circle_stroke(c, 13.0, Stroke::new(6.0, dark));
    p.circle_stroke(c, 13.0, Stroke::new(2.5, PICK));
    for a in [vec2(-1.0, 0.0), vec2(1.0, 0.0), vec2(0.0, -1.0), vec2(0.0, 1.0)] {
        p.line_segment([c + a * 13.0, c + a * 19.0], Stroke::new(2.5, PICK));
    }

    if age < 0.0 || age > PULSE_S {
        return false;
    }
    // Three rings shrinking onto the marker.
    let t = (age / PULSE_S) as f32;
    for k in 0..3 {
        let f = (t * 1.5 - k as f32 * 0.25).clamp(0.0, 1.0);
        if f <= 0.0 || f >= 1.0 {
            continue;
        }
        let radius = 13.0 + (1.0 - f) * 80.0;
        p.circle_stroke(c, radius, Stroke::new(3.0, theme::alpha(PICK, 1.0 - f)));
    }
    true
}

/// A small padlock centred on `c`.
fn padlock(p: &egui::Painter, c: Pos2, size: f32, color: Color32) {
    let body = Rect::from_center_size(c + vec2(0.0, size * 0.2), vec2(size, size * 0.65));
    p.rect_filled(body, CornerRadius::same(1), color);
    let r = size * 0.3;
    let top = body.top();
    let pts: Vec<Pos2> = (0..=8)
        .map(|i| {
            let a = std::f32::consts::PI * (i as f32 / 8.0);
            pos2(c.x - r * a.cos(), top - r * a.sin())
        })
        .collect();
    p.add(Shape::line(pts, Stroke::new((size * 0.15).max(1.0), color)));
}

/// Padlock marks on locked tracks and vias (zoomed in) and locked parts.
fn paint_locks(p: &egui::Painter, v: &View, st: &ViewerState) {
    let board = &st.history.state().board;
    let color = Color32::from_rgb(255, 210, 90);
    if v.zoom > 8.0 {
        for s in board.segments.values().filter(|s| s.locked) {
            let c = v.screen_of([(s.start[0] + s.end[0]) / 2.0, (s.start[1] + s.end[1]) / 2.0]);
            if v.rect.contains(c) {
                padlock(p, c, 8.0, color);
            }
        }
        for via in board.vias.values().filter(|x| x.locked) {
            let c = v.screen_of(via.position);
            if v.rect.contains(c) {
                padlock(p, c + vec2(v.len(via.diameter_mm / 2.0) + 5.0, 0.0), 8.0, color);
            }
        }
    }
    for fp in board.footprints.values().filter(|f| f.locked) {
        let (lo, hi) = footprint_box(fp);
        let r = Rect::from_two_pos(v.screen_of(lo), v.screen_of(hi));
        if v.rect.intersects(r) {
            padlock(p, r.left_top() + vec2(-6.0, -6.0), 9.0, color);
        }
    }
}

/// Placement score in the bottom-right; during a drag, with the change.
fn paint_score(p: &egui::Painter, v: &View, st: &mut ViewerState) {
    let (now, during) = st.scores();
    let at = v.rect.right_bottom() + vec2(-8.0, -8.0);
    let font = FontId::monospace(11.0);
    let grey = Color32::from_gray(170);
    let Some(d) = during else {
        p.text(at, Align2::RIGHT_BOTTOM, format!("Wire {:.1} mm  Crossings {}", now.wire_mm, now.crossings), font, grey);
        return;
    };
    let dw = d.wire_mm - now.wire_mm;
    let dx = d.crossings as i64 - now.crossings as i64;
    let tone = |delta: f64| if delta < -1e-9 { BETTER } else if delta > 1e-9 { WORSE } else { grey };
    let mut job = egui::text::LayoutJob::default();
    let fmt = |c: Color32| egui::TextFormat { font_id: font.clone(), color: c, ..Default::default() };
    job.append(&format!("Wire {:.1} mm ", d.wire_mm), 0.0, fmt(grey));
    job.append(&format!("({}{:.1})", if dw > 0.0 { "+" } else { "−" }, dw.abs()), 0.0, fmt(tone(dw)));
    job.append(&format!("  Crossings {} ", d.crossings), 0.0, fmt(grey));
    job.append(&format!("({}{})", if dx > 0 { "+" } else if dx < 0 { "−" } else { "±" }, dx.abs()), 0.0, fmt(tone(dx as f64)));
    let galley = p.layout_job(job);
    p.galley(at - galley.size(), galley, grey);
}

fn toolbar(ui: &mut Ui, st: &mut ViewerState) {
    let time = ui.input(|i| i.time);
    ui.horizontal_wrapped(|ui| {
        let (label, color) = st.connection_label();
        egui::Frame::new()
            .fill(theme::alpha(color, 0.25))
            .stroke(Stroke::new(1.0, color))
            .corner_radius(CornerRadius::same(9))
            .inner_margin(egui::Margin::symmetric(8, 2))
            .show(ui, |ui| {
                ui.colored_label(color, label);
            });

        ui.add(egui::TextEdit::singleline(&mut st.ws_url).desired_width(170.0))
            .on_hover_text("pcb-bridge WebSocket URL");
        if st.link.is_some() {
            if ui.button("Disconnect").clicked() {
                st.disconnect(time);
            }
        } else if ui.button("Connect").clicked() {
            let ctx = ui.ctx().clone();
            st.connect(&ctx, time);
        }
        if st.mode == SourceMode::Remote && st.link.is_none() && ui.button("Demo").clicked() {
            st.start_demo(time);
        }
        if st.can_open_file() {
            match st.loading() {
                Some(what) => {
                    ui.spinner();
                    ui.label(what);
                }
                None => {
                    if ui.button("Open…").on_hover_text("Open a .kicad_pcb file (or drop one on the window)").clicked() {
                        st.open_file_dialog(time);
                    }
                }
            }
        }
        ui.separator();

        let mut follow = st.follow_live;
        if ui.toggle_value(&mut follow, "Follow Live").changed() {
            st.follow_live = follow;
            if follow {
                st.history.follow_live();
            }
        }

        let stages = st.history.head().meta.stages.clone();
        let current = match st.diff {
            DiffMode::Off => "Diff: off".to_string(),
            DiffMode::LatestStage => "Diff: latest stage".to_string(),
            DiffMode::Stage(i) => format!(
                "Diff: {}",
                stages.get(i).map_or("?", |s| s.label.as_str())
            ),
        };
        egui::ComboBox::from_id_salt("diff-vs-stage")
            .selected_text(current)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut st.diff, DiffMode::Off, "Off");
                ui.selectable_value(&mut st.diff, DiffMode::LatestStage, "Latest stage");
                for (i, s) in stages.iter().enumerate() {
                    ui.selectable_value(
                        &mut st.diff,
                        DiffMode::Stage(i),
                        format!("{} (from #{})", s.label, s.started_seq),
                    );
                }
            });

        if ui.button("Fit").on_hover_text("Fit to board").clicked() {
            st.camera.fit_pending = true;
        }
        ui.toggle_value(&mut st.grid_snap, "Grid snap");
        let mut bottom = st.bottom_view;
        if ui.toggle_value(&mut bottom, "Bottom view").on_hover_text("See the board from underneath (B)").changed() {
            st.set_bottom_view(bottom);
        }
        let mut measuring = st.measure.is_some();
        if ui.toggle_value(&mut measuring, "Measure").on_hover_text("Distances and copper gaps (M)").changed() {
            st.toggle_measure();
        }
        ui.toggle_value(&mut st.allow_overlaps, "Allow overlaps")
            .on_hover_text("Let moves through that overlap other parts or leave the board, with a warning");
        ui.toggle_value(&mut st.move_companions, "Move companions")
            .on_hover_text("Moving a part takes its decoupling caps and KiCad group along. Hold Alt as you start to move it alone.");
        ui.separator();
        if ui.add_enabled(st.can_undo(), egui::Button::new("Undo")).on_hover_text("Undo the last move or routed connection (Ctrl+Z)").clicked() {
            st.undo(time);
        }
        if ui.add_enabled(st.can_redo(), egui::Button::new("Redo")).on_hover_text("Redo (Ctrl+Y)").clicked() {
            st.redo(time);
        }
        ui.separator();
        let find = ui.add(egui::TextEdit::singleline(&mut st.find_text).hint_text("Find part or net").desired_width(120.0));
        if find.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
            let text = st.find_text.clone();
            st.find(time, &text);
        }
    });
}

/// Bring a box into view: centred, zoom kept when it fits (if asked),
/// otherwise fitted with a 20% margin.
fn focus(st: &mut ViewerState, rect: Rect, f: crate::state::Focus) {
    let w = ((f.hi[0] - f.lo[0]).max(0.5) * 1.2) as f32;
    let h = ((f.hi[1] - f.lo[1]).max(0.5) * 1.2) as f32;
    let fits = w * st.camera.zoom <= rect.width() && h * st.camera.zoom <= rect.height();
    if !(f.keep_zoom && fits) {
        st.camera.zoom = (rect.width() / w).min(rect.height() / h).clamp(MIN_ZOOM, MAX_ZOOM);
    }
    st.camera.center = [(f.lo[0] + f.hi[0]) / 2.0, (f.lo[1] + f.hi[1]) / 2.0];
}

fn fit(st: &mut ViewerState, rect: Rect) {
    let Some((lo, hi)) = st.history.state().board.bounds() else {
        return;
    };
    let w = (hi[0] - lo[0]).max(1.0) as f32;
    let h = (hi[1] - lo[1]).max(1.0) as f32;
    let zoom = ((rect.width() - 40.0) / w).min((rect.height() - 40.0) / h);
    st.camera.zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
    st.camera.center = [(lo[0] + hi[0]) / 2.0, (lo[1] + hi[1]) / 2.0];
    st.camera.fit_pending = false;
}

/// Grid spacing (mm) that keeps lines at least ~12 px apart.
fn grid_step(zoom: f32) -> f64 {
    for s in [0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 25.0, 50.0, 100.0] {
        if s as f32 * zoom >= 12.0 {
            return s;
        }
    }
    100.0
}

fn is_convex(pts: &[Pos2]) -> bool {
    let n = pts.len();
    if n < 4 {
        return n == 3;
    }
    let mut sign = 0.0f32;
    for i in 0..n {
        let a = pts[i];
        let b = pts[(i + 1) % n];
        let c = pts[(i + 2) % n];
        let cross = (b - a).x * (c - b).y - (b - a).y * (c - b).x;
        if cross.abs() > 1e-3 {
            if sign == 0.0 {
                sign = cross.signum();
            } else if cross.signum() != sign {
                return false;
            }
        }
    }
    true
}

fn paint_outline_and_grid(p: &egui::Painter, v: &View, st: &ViewerState) {
    let board = &st.history.state().board;
    let outline: Vec<Pos2> = board.outline.iter().map(|q| v.screen_of(*q)).collect();
    if outline.len() >= 3 && is_convex(&outline) {
        p.add(Shape::convex_polygon(outline.clone(), theme::BOARD_FILL, Stroke::NONE));
    }
    if st.layers.show_grid {
        let g = grid_step(v.zoom);
        let (lo, hi) = v.visible();
        let stroke = Stroke::new(1.0, theme::GRID);
        let major = Stroke::new(1.0, theme::alpha(theme::GRID, 0.6));
        let mut x = (lo[0] / g).floor() * g;
        let mut n = 0;
        while x <= hi[0] && n < 2000 {
            let s = if ((x / (g * 10.0)).round() * g * 10.0 - x).abs() < g * 1e-3 { major } else { stroke };
            p.vline(v.screen_of([x, 0.0]).x, v.rect.y_range(), s);
            x += g;
            n += 1;
        }
        let mut y = (lo[1] / g).floor() * g;
        n = 0;
        while y <= hi[1] && n < 2000 {
            let s = if ((y / (g * 10.0)).round() * g * 10.0 - y).abs() < g * 1e-3 { major } else { stroke };
            p.hline(v.rect.x_range(), v.screen_of([0.0, y]).y, s);
            y += g;
            n += 1;
        }
    }
    if outline.len() >= 2 && st.layers.is_visible(LayerId::EdgeCuts) {
        p.add(Shape::closed_line(
            outline,
            Stroke::new(1.5, theme::layer_color(LayerId::EdgeCuts)),
        ));
    }
}

/// Alpha and glow for an item given diff mode and the selected net.
struct Look {
    alpha: f32,
    glow: bool,
    selected: bool,
}

fn look(st: &ViewerState, base: Option<u64>, item: SpatialItem, net: NetId, layer_alpha: f32) -> Look {
    let selected = st.selected_net().is_some_and(|n| n == net && n != 0);
    let hovered = !selected && net != 0 && st.hover_net == Some(net) && st.selected_net() != Some(net);
    match base {
        Some(b) => {
            let new = st.item_created(item).is_some_and(|s| s > b);
            Look {
                alpha: if new { 1.0 } else { 0.25 * layer_alpha.max(0.4) },
                glow: new,
                selected,
            }
        }
        None => Look {
            alpha: if selected || hovered { 1.0 } else { layer_alpha },
            glow: false,
            selected,
        },
    }
}

fn tint(c: Color32, look: &Look) -> Color32 {
    let c = if look.selected { c.lerp_to_gamma(theme::HIGHLIGHT, 0.45) } else { c };
    theme::alpha(c, look.alpha)
}

fn draw_segment(p: &egui::Painter, v: &View, s: &TrackSegment, color: Color32, glow: bool) {
    let a = v.screen_of(s.start);
    let b = v.screen_of(s.end);
    let w = v.len(s.width_mm).max(1.0);
    if glow {
        p.line_segment([a, b], Stroke::new(w + 6.0, theme::alpha(theme::GLOW, 0.3)));
    }
    p.line_segment([a, b], Stroke::new(w, color));
    if w > 3.0 {
        p.circle_filled(a, w / 2.0, color);
        p.circle_filled(b, w / 2.0, color);
    }
}

fn pad_polygon(v: &View, pad: &Pad, grow: f64) -> Vec<Pos2> {
    let hw = pad.size_mm[0] / 2.0 + grow;
    let hh = pad.size_mm[1] / 2.0 + grow;
    [[-hw, -hh], [hw, -hh], [hw, hh], [-hw, hh]]
        .into_iter()
        .map(|c| v.screen_of(local_to_board(pad.position, pad.rotation_deg, c)))
        .collect()
}

fn draw_pad(p: &egui::Painter, v: &View, pad: &Pad, color: Color32, glow: bool) {
    let c = v.screen_of(pad.position);
    let r = v.len(pad.size_mm[0].min(pad.size_mm[1]) / 2.0).max(1.0);
    if glow {
        p.circle_filled(c, r + 4.0 + v.len(pad.size_mm[0].max(pad.size_mm[1]) / 2.0) * 0.3, theme::alpha(theme::GLOW, 0.25));
    }
    match pad.shape {
        PadShape::Circle => {
            p.circle_filled(c, r, color);
        }
        PadShape::Oval if (pad.size_mm[0] - pad.size_mm[1]).abs() > 1e-6 => {
            // Capsule: a rectangle between two end circles along the long axis.
            let long_x = pad.size_mm[0] > pad.size_mm[1];
            let half = (pad.size_mm[0].max(pad.size_mm[1]) - pad.size_mm[0].min(pad.size_mm[1])) / 2.0;
            let (e1, e2) = if long_x { ([-half, 0.0], [half, 0.0]) } else { ([0.0, -half], [0.0, half]) };
            let a = v.screen_of(local_to_board(pad.position, pad.rotation_deg, e1));
            let b = v.screen_of(local_to_board(pad.position, pad.rotation_deg, e2));
            p.line_segment([a, b], Stroke::new(r * 2.0, color));
            p.circle_filled(a, r, color);
            p.circle_filled(b, r, color);
        }
        _ => {
            p.add(Shape::convex_polygon(pad_polygon(v, pad, 0.0), color, Stroke::NONE));
        }
    }
}

fn draw_via(p: &egui::Painter, v: &View, via: &Via, ring: Color32, glow: bool) {
    let c = v.screen_of(via.position);
    let r = v.len(via.diameter_mm / 2.0).max(1.5);
    if glow {
        p.circle_filled(c, r + 4.0, theme::alpha(theme::GLOW, 0.3));
    }
    p.circle_filled(c, r, ring);
    p.circle_filled(c, v.len(via.drill_mm / 2.0).max(0.75), theme::DRILL);
}

/// Poured zone copper on `layer`, as one mesh of row spans per zone. When
/// zoomed out, rows are merged so each drawn row is at least a pixel.
fn paint_zone_fills(p: &egui::Painter, v: &View, st: &ViewerState, layer: LayerId, color: Color32, a: f32) {
    use crate::zones::ROW_MM;
    let board = &st.history.state().board;
    let (lo, hi) = v.visible();
    let stride = ((1.0 / (v.zoom as f64 * ROW_MM)).ceil() as usize).max(1);
    for z in board.zones.values().filter(|z| z.layer == layer) {
        let Some(spans) = st.zone_cache.spans.get(&z.id) else { continue };
        let selected = st.selection.net == Some(z.net_id) && z.net_id != 0;
        let fill = theme::alpha(color, if selected { (a * 2.2).min(0.6) } else { a });
        let first = (((lo[1] - spans.y0) / ROW_MM).floor().max(0.0) as usize) / stride * stride;
        let last = (((hi[1] - spans.y0) / ROW_MM).ceil().max(0.0) as usize).min(spans.rows.len());
        let mut mesh = egui::Mesh::default();
        let mut r = first;
        while r < last {
            let top = spans.y0 + (r as f64 - 0.5) * ROW_MM;
            let bottom = top + stride as f64 * ROW_MM;
            for sp in &spans.rows[r] {
                let (x0, x1) = ((sp[0] as f64).max(lo[0]), (sp[1] as f64).min(hi[0]));
                if x1 > x0 {
                    mesh.add_colored_rect(Rect::from_two_pos(v.screen_of([x0, top]), v.screen_of([x1, bottom])), fill);
                }
            }
            r += stride;
        }
        if !mesh.is_empty() {
            p.add(Shape::mesh(mesh));
        }
    }
}

/// Keep-out areas: a dashed outline (once per KiCad zone, on its first
/// visible layer).
/// Footprint outlines: silkscreen, fab, courtyard and the rest, over the
/// copper the way KiCad draws them. The side being worked on (the active
/// copper layer's) is bright; the other side is dimmed.
fn paint_footprint_drawings(p: &egui::Painter, v: &View, st: &ViewerState) {
    let board = &st.history.state().board;
    let back_active = st.layers.active == LayerId::BCu;
    let (lo, hi) = v.visible();
    let shown = |q: [f64; 2], m: f64| q[0] >= lo[0] - m && q[0] <= hi[0] + m && q[1] >= lo[1] - m && q[1] <= hi[1] + m;
    for fp in board.footprints.values() {
        // Most parts are well under 40 mm across; skip those far off screen.
        if !shown(fp.position, 40.0) {
            continue;
        }
        for g in &fp.graphics {
            if g.layer == LayerId::EdgeCuts || !st.layers.is_visible(g.layer) {
                continue;
            }
            let back = matches!(g.layer.kicad_name(), Some(n) if n.starts_with("B."));
            let a = if back == back_active { 0.9 } else { 0.45 };
            let color = theme::alpha(theme::layer_color(g.layer), a);
            let (pts, closed) = g.board_points(fp);
            let pts: Vec<Pos2> = pts.into_iter().map(|q| v.screen_of(q)).collect();
            let stroke = Stroke::new(v.len(g.width_mm).max(1.0), color);
            if g.filled && pts.len() >= 3 {
                p.add(Shape::convex_polygon(pts, color, stroke));
            } else if closed {
                p.add(Shape::closed_line(pts, stroke));
            } else {
                p.add(Shape::line(pts, stroke));
            }
        }
    }
}

fn paint_keepouts(p: &egui::Painter, v: &View, st: &ViewerState) {
    let board = &st.history.state().board;
    let mut drawn = std::collections::BTreeSet::new();
    for z in board.zones.values() {
        if z.keepout.is_none() || z.outline.len() < 3 || !st.layers.is_visible(z.layer) {
            continue;
        }
        if !drawn.insert(z.kicad_uuid.clone().unwrap_or_else(|| z.id.to_string())) {
            continue;
        }
        let mut pts: Vec<Pos2> = z.outline.iter().map(|q| v.screen_of(*q)).collect();
        pts.push(pts[0]);
        let stroke = Stroke::new(1.2, Color32::from_rgb(230, 80, 80));
        p.extend(Shape::dashed_line(&pts, stroke, 6.0, 4.0));
        if !z.name.is_empty() {
            p.text(pts[0] + egui::vec2(4.0, 4.0), egui::Align2::LEFT_TOP, &z.name, egui::FontId::proportional(10.0), stroke.color);
        }
    }
}

fn paint_copper(p: &egui::Painter, v: &View, st: &ViewerState) {
    let state = st.history.state();
    let board = &state.board;
    let index = st.history.index();
    let (lo, hi) = v.visible();
    let items = index.query_rect(lo, hi);
    let base = st.diff_base();
    let active = st.layers.active;

    // Non-active copper layers bottom-up at 0.35, then the active layer at 0.95.
    let mut order: Vec<LayerId> = st.board_layers().into_iter().rev().filter(|l| *l != active).collect();
    order.push(active);
    for layer in order {
        if !st.layers.is_visible(layer) {
            continue;
        }
        let layer_alpha = if layer == active { 0.95 } else { 0.35 };
        let color = theme::layer_color(layer);
        paint_zone_fills(p, v, st, layer, color, if layer == active { 0.24 } else { 0.1 });
        for item in &items {
            if let SpatialItem::Segment(id) = item {
                if let Some(s) = board.segments.get(id) {
                    if s.layer == layer {
                        let lk = look(st, base, *item, s.net_id, layer_alpha);
                        draw_segment(p, v, s, tint(color, &lk), lk.glow);
                    }
                }
            }
        }
    }

    // Pads and vias above all copper.
    for item in &items {
        match item {
            SpatialItem::Pad(id) => {
                let Some(pad) = index.find_pad(board, *id) else { continue };
                let copper: Vec<LayerId> = pad.copper_layers().collect();
                let tht = copper.len() > 1;
                let shown = copper.iter().any(|l| st.layers.is_visible(*l));
                if !shown {
                    continue;
                }
                let on_active = copper.contains(&active);
                let base_color = if tht {
                    theme::THT_PAD
                } else {
                    theme::layer_color(copper.first().copied().unwrap_or(LayerId::FCu))
                };
                let lk = look(st, base, *item, pad.net_id, if on_active || tht { 0.9 } else { 0.5 });
                draw_pad(p, v, pad, tint(base_color, &lk), lk.glow);
                if tht {
                    p.circle_filled(v.screen_of(pad.position), v.len(pad.size_mm[0].min(pad.size_mm[1]) * 0.3).max(0.75), theme::DRILL);
                }
            }
            SpatialItem::Via(id) => {
                let Some(via) = board.vias.get(id) else { continue };
                let shown = pcb_core::COPPER_LAYERS
                    .iter()
                    .any(|l| via.on_layer(*l) && st.layers.is_visible(*l));
                if !shown {
                    continue;
                }
                let lk = look(st, base, *item, via.net_id, 0.9);
                draw_via(p, v, via, tint(theme::VIA_RING, &lk), lk.glow);
            }
            SpatialItem::Segment(_) => {}
        }
    }

    // Selected item outline.
    if let Some(item) = st.selection.item {
        let stroke = Stroke::new(2.0, theme::HIGHLIGHT);
        match item {
            SpatialItem::Pad(id) => {
                if let Some(pad) = index.find_pad(board, id) {
                    let poly = pad_polygon(v, pad, 0.05);
                    p.add(Shape::closed_line(poly, stroke));
                }
            }
            SpatialItem::Via(id) => {
                if let Some(via) = board.vias.get(&id) {
                    p.circle_stroke(v.screen_of(via.position), v.len(via.diameter_mm / 2.0) + 3.0, stroke);
                }
            }
            SpatialItem::Segment(id) => {
                if let Some(s) = board.segments.get(&id) {
                    p.line_segment([v.screen_of(s.start), v.screen_of(s.end)], Stroke::new(1.0, Color32::BLACK));
                }
            }
        }
    }
    for fp in st.selected_parts().iter().filter_map(|r| board.footprints.get(r)) {
        let mut r = Rect::NOTHING;
        for pad in &fp.pads {
            let (a, b) = pad.bounds();
            r = r.union(Rect::from_two_pos(v.screen_of(a), v.screen_of(b)));
        }
        // The body and courtyard too, not just the pads.
        for g in fp.graphics.iter().filter(|g| !g.layer.is_copper() && g.layer != LayerId::EdgeCuts) {
            for q in g.board_points(fp).0 {
                r = r.union(Rect::from_two_pos(v.screen_of(q), v.screen_of(q)));
            }
        }
        if r.is_positive() {
            p.rect_stroke(r.expand(4.0), CornerRadius::same(2), Stroke::new(1.0, theme::alpha(theme::HIGHLIGHT, 0.7)), StrokeKind::Outside);
            p.text(r.left_top() - vec2(0.0, 4.0), Align2::LEFT_BOTTOM, &fp.reference, FontId::proportional(12.0), theme::HIGHLIGHT);
        }
    }
}

/// Nets with this many pads or more count as plane nets, whose airwires are
/// hidden unless "plane ratsnest" is on (planes are not modelled).
const PLANE_NET_PADS: usize = 40;


fn paint_ratsnest(p: &egui::Painter, v: &View, st: &mut ViewerState) {
    if !st.layers.show_ratsnest {
        return;
    }
    let picked = st.selection.airwire;
    let show_planes = st.layers.show_plane_ratsnest;
    let pads_per_net: std::collections::BTreeMap<NetId, usize> =
        st.net_stats().iter().map(|(n, s)| (*n, s.pads)).collect();
    let selected = st.selected_net();
    let plane_names: std::collections::BTreeSet<NetId> = st
        .history
        .state()
        .board
        .nets
        .iter()
        .filter(|(_, n)| pcb_core::is_power_net_name(n))
        .map(|(id, _)| *id)
        .collect();
    let rn = st.history.ratsnest();
    let (lo, hi) = v.visible();
    let stroke = Stroke::new(1.0, theme::alpha(theme::RATSNEST, 0.7));
    let sel_stroke = Stroke::new(1.5, theme::HIGHLIGHT);
    let hover_stroke = Stroke::new(1.2, theme::alpha(theme::HIGHLIGHT, 0.9));
    let hovered = st.hover_net;
    for (net, wires) in rn {
        let plane = pads_per_net.get(net).copied().unwrap_or(0) >= PLANE_NET_PADS
            || plane_names.contains(net);
        if !show_planes && plane && selected != Some(*net) {
            continue;
        }
        let s = if selected == Some(*net) {
            sel_stroke
        } else if hovered == Some(*net) {
            hover_stroke
        } else {
            stroke
        };
        for w in wires {
            let minx = w.from[0].min(w.to[0]);
            let maxx = w.from[0].max(w.to[0]);
            let miny = w.from[1].min(w.to[1]);
            let maxy = w.from[1].max(w.to[1]);
            if maxx < lo[0] || minx > hi[0] || maxy < lo[1] || miny > hi[1] {
                continue;
            }
            p.extend(Shape::dashed_line(&[v.screen_of(w.from), v.screen_of(w.to)], s, 5.0, 3.0));
        }
    }
    // The clicked airwire, thick; forgotten once it is routed.
    if let Some((net, a, b)) = picked {
        let near = |x: [f64; 2], y: [f64; 2]| (x[0] - y[0]).abs() < 1e-6 && (x[1] - y[1]).abs() < 1e-6;
        let still = rn.get(&net).is_some_and(|ws| ws.iter().any(|w| (near(w.from, a) && near(w.to, b)) || (near(w.from, b) && near(w.to, a))));
        if still {
            p.line_segment([v.screen_of(a), v.screen_of(b)], Stroke::new(3.0, theme::HIGHLIGHT));
        } else {
            st.selection.airwire = None;
        }
    }
}

/// The airwire nearest `b` within `tol` (plane nets only when their
/// airwires are shown).
fn airwire_at(st: &mut ViewerState, b: [f64; 2], tol: f64) -> Option<(NetId, [f64; 2], [f64; 2])> {
    if !st.layers.show_ratsnest {
        return None;
    }
    let wires: Vec<(NetId, [f64; 2], [f64; 2])> =
        st.history.ratsnest().iter().flat_map(|(n, ws)| ws.iter().map(move |w| (*n, w.from, w.to))).collect();
    let planes = st.layers.show_plane_ratsnest;
    wires
        .into_iter()
        .map(|w| (pcb_core::geometry::point_segment_distance(b, w.1, w.2), w))
        .filter(|(d, _)| *d <= tol * 1.5)
        .filter(|(_, w)| planes || !is_plane_net(st, w.0))
        .min_by(|x, y| x.0.total_cmp(&y.0))
        .map(|(_, w)| w)
}

/// Where a measure click lands: a pad or via centre, else the grid.
fn measure_point(st: &ViewerState, v: &View, h: Pos2, item: Option<SpatialItem>) -> crate::finish::MeasurePoint {
    let b = &st.history.state().board;
    let at = match item {
        Some(SpatialItem::Pad(id)) => st.history.index().find_pad(b, id).map(|p| p.position),
        Some(SpatialItem::Via(id)) => b.vias.get(&id).map(|x| x.position),
        _ => None,
    };
    let at = at.unwrap_or_else(|| {
        let p = v.board_of(h);
        if st.grid_snap {
            let g = grid_step(v.zoom);
            [(p[0] / g).round() * g, (p[1] / g).round() * g]
        } else {
            p
        }
    });
    crate::finish::MeasurePoint { at, item }
}

/// The ruler from A to B (or to the pointer while B is not set).
fn paint_measure(p: &egui::Painter, v: &View, st: &ViewerState, pointer: Option<[f64; 2]>) {
    let Some(m) = st.measure else { return };
    let hint = match (m.a, m.b) {
        (None, _) => "Measure: click the first point (Esc or M ends)",
        (Some(_), None) => "Measure: click the second point",
        _ => "Measure: click to start again",
    };
    p.text(v.rect.left_top() + vec2(8.0, 8.0), Align2::LEFT_TOP, hint, FontId::proportional(12.0), MEASURE);
    let Some(a) = m.a else { return };
    let Some(b) = m.b.map(|x| x.at).or(pointer) else { return };
    let (sa, sb) = (v.screen_of(a.at), v.screen_of(b));
    let stroke = Stroke::new(1.5, MEASURE);
    p.line_segment([sa, sb], stroke);
    for c in [sa, sb] {
        p.circle_stroke(c, 4.0, stroke);
    }
    let (dx, dy) = (b[0] - a.at[0], b[1] - a.at[1]);
    let mut text = format!(
        "Δx {:.3}  Δy {:.3}  d {:.3} mm  {:.1}°",
        dx,
        dy,
        dx.hypot(dy),
        dy.atan2(dx).to_degrees()
    );
    if m.b.is_some() {
        if let Some(g) = st.measure_gap() {
            text.push_str(&format!("  gap {g:.3} mm"));
        }
    }
    let galley = p.layout_no_wrap(text, FontId::monospace(12.0), MEASURE);
    let at = pos2((sa.x + sb.x) / 2.0, (sa.y + sb.y) / 2.0) + vec2(10.0, 10.0);
    let r = Rect::from_min_size(at, galley.size() + vec2(10.0, 6.0));
    p.rect_filled(r, CornerRadius::same(4), Color32::from_black_alpha(210));
    p.galley(r.min + vec2(5.0, 3.0), galley, MEASURE);
}

/// Reference designators at each part's box centre, as KiCad draws
/// `${REFERENCE}` on the fab layer (SPEC 12.8).
fn paint_references(p: &egui::Painter, v: &View, st: &ViewerState) {
    if !st.layers.show_references {
        return;
    }
    let board = &st.history.state().board;
    let back_active = st.layers.active == LayerId::BCu;
    let (vlo, vhi) = v.visible();
    for fp in board.footprints.values() {
        let (lo, hi) = footprint_box(fp);
        if hi[0] < vlo[0] || lo[0] > vhi[0] || hi[1] < vlo[1] || lo[1] > vhi[1] {
            continue;
        }
        let mm = ((hi[0] - lo[0]).min(hi[1] - lo[1]) * 0.4).min(1.5);
        let px = v.len(mm);
        if px < 6.0 {
            continue;
        }
        let back = fp.layer == LayerId::BCu;
        let fab = LayerId::from_kicad_name(if back { "B.Fab" } else { "F.Fab" }).unwrap_or(fp.layer);
        let a = if back == back_active { 0.95 } else { 0.45 };
        let c = v.screen_of([(lo[0] + hi[0]) / 2.0, (lo[1] + hi[1]) / 2.0]);
        p.text(c, Align2::CENTER_CENTER, &fp.reference, FontId::proportional(px), theme::alpha(theme::layer_color(fab), a));
    }
}

/// Suggested pin swaps: a cyan double arrow between the two pads.
fn paint_pin_swaps(p: &egui::Painter, v: &View, st: &ViewerState) {
    let Some((r, swaps)) = &st.pin_swaps else { return };
    let board = &st.history.state().board;
    let Some(fp) = board.footprints.get(r) else { return };
    let at = |n: &str| fp.pads.iter().find(|q| q.pad_number == n).map(|q| v.screen_of(q.position));
    let stroke = Stroke::new(2.0, SWAP);
    for s in swaps {
        if let (Some(a), Some(b)) = (at(&s.pad_a), at(&s.pad_b)) {
            p.arrow(a, b - a, stroke);
            p.arrow(b, a - b, stroke);
        }
    }
}

/// Returns whether the overlay is still fading (needs another frame).
fn paint_wavefront(p: &egui::Painter, v: &View, st: &mut ViewerState, time: f64) -> bool {
    let Some(w) = st.history.state().meta.wavefront.clone() else {
        return false;
    };
    let seen = match st.wavefront_seen {
        Some((seq, t)) if seq == w.seq => t,
        _ => {
            st.wavefront_seen = Some((w.seq, time));
            time
        }
    };
    let a = (1.0 - (time - seen) / WAVEFRONT_FADE_S) as f32;
    if a <= 0.0 || !st.layers.show_wavefront {
        return false;
    }
    let cell = (v.len(0.1)).clamp(2.0, 8.0);
    let fill = theme::alpha(theme::WAVEFRONT, 0.35 * a);
    for c in &w.explored_cells {
        let s = v.screen_of([c[0] as f64, c[1] as f64]);
        p.rect_filled(Rect::from_center_size(s, vec2(cell, cell)), CornerRadius::ZERO, fill);
    }
    if w.active_path.len() >= 2 {
        let pts: Vec<Pos2> = w.active_path.iter().map(|c| v.screen_of([c[0] as f64, c[1] as f64])).collect();
        p.add(Shape::line(pts, Stroke::new(2.0, theme::alpha(theme::ACTIVE_PATH, a))));
    }
    true
}

/// Paints annotation badges; returns their hit rectangles.
fn paint_annotations(p: &egui::Painter, v: &View, st: &ViewerState) -> Vec<(Rect, String)> {
    let mut hits = Vec::new();
    if !st.layers.show_annotations {
        return hits;
    }
    for a in st.history.state().meta.annotations.values() {
        let at = v.screen_of([a.x_mm, a.y_mm]);
        if !v.rect.expand(200.0).contains(at) {
            continue;
        }
        let color = theme::severity_color(a.severity);
        let selected = st.selection.annotation.as_deref() == Some(a.id.as_str());
        let galley = p.layout_no_wrap(a.text.clone(), FontId::proportional(12.0), Color32::WHITE);
        let box_rect = Rect::from_min_size(at + vec2(12.0, -10.0), galley.size() + vec2(12.0, 6.0));
        p.line_segment([at, box_rect.left_center()], Stroke::new(1.0, color));
        p.circle_filled(at, 5.0, color);
        p.circle_stroke(at, 5.0, Stroke::new(1.0, Color32::BLACK));
        p.rect_filled(box_rect, CornerRadius::same(4), Color32::from_black_alpha(200));
        p.rect_stroke(
            box_rect,
            CornerRadius::same(4),
            Stroke::new(if selected { 2.0 } else { 1.0 }, color),
            StrokeKind::Inside,
        );
        p.galley(box_rect.min + vec2(6.0, 3.0), galley, Color32::WHITE);
        hits.push((box_rect.union(Rect::from_center_size(at, vec2(12.0, 12.0))), a.id.clone()));
    }
    hits
}

fn tooltip_text(st: &ViewerState, item: SpatialItem, at: [f64; 2]) -> String {
    let state = st.history.state();
    let b = &state.board;
    let net_name = |n: NetId| b.net_name(n).filter(|s| !s.is_empty()).unwrap_or("(no net)").to_string();
    let coords = format!("{:.3}, {:.3} mm", at[0], at[1]);
    match item {
        SpatialItem::Segment(id) => match b.segments.get(&id) {
            Some(s) => format!(
                "Track  {}\nLayer  {}\nWidth  {:.3} mm\n{coords}",
                net_name(s.net_id),
                s.layer.kicad_name().unwrap_or("?"),
                s.width_mm
            ),
            None => coords,
        },
        SpatialItem::Via(id) => match b.vias.get(&id) {
            Some(v) => format!(
                "Via  {}\n{} – {}\n⌀ {:.3} / drill {:.3} mm\n{coords}",
                net_name(v.net_id),
                v.start_layer.kicad_name().unwrap_or("?"),
                v.end_layer.kicad_name().unwrap_or("?"),
                v.diameter_mm,
                v.drill_mm
            ),
            None => coords,
        },
        SpatialItem::Pad(id) => match st.history.index().find_pad(b, id) {
            Some(p) => format!(
                "Pad  {}.{}\nNet  {}\nLayer  {}\nSize  {:.3} × {:.3} mm\n{coords}",
                p.footprint_ref,
                p.pad_number,
                net_name(p.net_id),
                p.copper_layers()
                    .filter_map(|l| l.kicad_name())
                    .collect::<Vec<_>>()
                    .join(", "),
                p.size_mm[0],
                p.size_mm[1]
            ),
            None => coords,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Persisted;

    /// The demo board's biggest part, and a spot on its body away from
    /// copper and from any smaller part.
    fn big_part_body(st: &ViewerState) -> (String, [f64; 2]) {
        let b = &st.history.state().board;
        let area = |fp: &pcb_core::Footprint| {
            let (lo, hi) = footprint_box(fp);
            (hi[0] - lo[0]) * (hi[1] - lo[1])
        };
        let big = b.footprints.values().max_by(|x, y| area(x).total_cmp(&area(y))).unwrap();
        let (lo, hi) = footprint_box(big);
        let n = 40;
        for i in 1..n {
            for j in 1..n {
                let p = [lo[0] + (hi[0] - lo[0]) * i as f64 / n as f64, lo[1] + (hi[1] - lo[1]) * j as f64 / n as f64];
                if st.history.index().hit_test(b, p, 0.3, None).is_none() && part_under(st, p).as_deref() == Some(big.reference.as_str()) {
                    return (big.reference.clone(), p);
                }
            }
        }
        panic!("no free spot on {}", big.reference);
    }

    #[test]
    fn a_click_or_drag_on_a_parts_body_picks_the_part() {
        let mut st = ViewerState::new(Persisted::default(), None);
        st.stop_router();
        let (r, p) = big_part_body(&st);
        assert_eq!(part_body_click(&st, p, None).as_deref(), Some(r.as_str()));
        assert_eq!(grabbable_footprint(&st, p, 0.1).as_deref(), Some(r.as_str()), "dragging the body grabs it");
        // A pad still selects as a pad; a track right under the pointer
        // stays selectable.
        let b = st.history.state().board.clone();
        let pad = b.footprints[&r].pads[0].clone();
        assert_eq!(part_body_click(&st, pad.position, Some(SpatialItem::Pad(pad.id))), None);
        if let Some(seg) = b.segments.values().find(|s| part_under(&st, s.start).as_deref() == Some(r.as_str())) {
            let mid = [(seg.start[0] + seg.end[0]) / 2.0, (seg.start[1] + seg.end[1]) / 2.0];
            assert_eq!(part_body_click(&st, mid, Some(SpatialItem::Segment(seg.id))), None);
        }
        // Away from every part, nothing.
        assert_eq!(part_under(&st, [-1000.0, -1000.0]), None);
    }
}
