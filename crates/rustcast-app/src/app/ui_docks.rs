//! OBS-style Bottom Docks: Scenes, Sources (with drag-to-reorder & right-click context menu),
//! Live WASAPI Audio Mixer, and Studio Broadcast Controls.

use super::{AudioTrackUi, RustCastApp};
use crate::icons::IconKind;
use crate::widgets::{self, StudioButtonStyle};
use crate::{layout, theme};
use eframe::egui::{self, Color32, CornerRadius, Pos2, Rect, RichText, Stroke, StrokeKind};
use rustcast_audio::AudioDeviceKind;
use rustcast_core::{CanvasTarget, LayerFitMode, LayerKind, LayerTransform, Scene};

enum SourceRowAction {
    BringToFront(usize),
    MoveUp(usize),
    MoveDown(usize),
    SendToBack(usize),
    Reorder { from: usize, to: usize },
    FitFull(u64),
    SetFitMode(u64, LayerFitMode),
    ToggleLock(u64),
    ToggleVisible(u64),
    Remove(u64),
}

impl RustCastApp {
    pub(super) fn draw_obs_bottom_docks(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("obs_docks")
            .resizable(true)
            .default_size(258.0)
            .size_range(215.0..=350.0)
            .frame(
                egui::Frame::new()
                    .fill(theme::BG_DEEP)
                    .inner_margin(egui::Margin::same(8)),
            )
            .show(ui, |ui| {
                let bounds = ui.available_rect_before_wrap();
                // Crisp 1px top divider strictly bounded to obs_docks (stops cleanly before Live Chat divider)
                let top_y = bounds.top() - 7.5;
                ui.painter().hline(
                    (bounds.left() - 8.0)..=(bounds.right() + 6.5),
                    top_y,
                    Stroke::new(1.0, theme::LINE),
                );

                ui.set_clip_rect(bounds);
                let avail_w = bounds.width().max(0.0);
                let avail_h = bounds.height().max(0.0);
                let gap = 8.0;
                let needs_hscroll = avail_w < layout::MIN_DOCKS_TOTAL_WIDTH;

                let draw_all_four = |app: &mut Self, ui: &mut egui::Ui, row_w: f32, row_h: f32| {
                    let row_origin = ui.cursor().min;
                    let [w_scenes, w_sources, w_audio, w_controls] =
                        layout::compute_dock_widths(row_w, gap);
                    let y0 = row_origin.y;
                    let x0 = row_origin.x;
                    let x1 = x0 + w_scenes + gap;
                    let x2 = x1 + w_sources + gap;
                    let x3 = x2 + w_audio + gap;
                    let r_scenes =
                        Rect::from_min_size(Pos2::new(x0, y0), egui::vec2(w_scenes, row_h));
                    let r_sources =
                        Rect::from_min_size(Pos2::new(x1, y0), egui::vec2(w_sources, row_h));
                    let r_audio =
                        Rect::from_min_size(Pos2::new(x2, y0), egui::vec2(w_audio, row_h));
                    let r_controls = Rect::from_min_max(
                        Pos2::new(x3, y0),
                        Pos2::new(
                            (x3 + w_controls).min(row_origin.x + row_w - 1.0),
                            y0 + row_h,
                        ),
                    );
                    let _ = ui.allocate_exact_size(egui::vec2(row_w, row_h), egui::Sense::hover());

                    app.draw_scenes_dock(ui, r_scenes);
                    app.draw_sources_dock(ui, r_sources);
                    app.draw_audio_dock(ui, r_audio);
                    app.draw_controls_dock(ui, r_controls);
                };

                if needs_hscroll {
                    egui::ScrollArea::horizontal()
                        .id_salt("obs_docks_hscroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            draw_all_four(
                                self,
                                ui,
                                layout::MIN_DOCKS_TOTAL_WIDTH,
                                (avail_h - 10.0).max(120.0),
                            );
                        });
                } else {
                    draw_all_four(self, ui, avail_w, avail_h);
                }
            });
    }

    fn draw_scenes_dock(&mut self, ui: &mut egui::Ui, rect: Rect) {
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
            |ui| {
                ui.set_clip_rect(rect);
                theme::dock_frame().show(ui, |ui| {
                    let inner_w = (rect.width() - 22.0).max(40.0);
                    let inner_h = (rect.height() - 22.0).max(100.0);
                    ui.set_min_size(egui::vec2(inner_w, inner_h));
                    ui.set_max_width(inner_w);

                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("SCENES")
                                .strong()
                                .size(11.0)
                                .color(theme::MUTED),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if widgets::icon_button(ui, IconKind::Minus, "Remove Scene").clicked()
                                && self.scenes.len() > 1
                            {
                                self.scenes.remove(self.active_scene);
                                if self.active_scene >= self.scenes.len() {
                                    self.active_scene = self.scenes.len() - 1;
                                }
                                self.selected_layer_id = None;
                                self.sync_scene_captures();
                            }
                            if widgets::icon_button(ui, IconKind::Plus, "Add Scene").clicked() {
                                let id = self.alloc_id();
                                let n = self.scenes.len() + 1;
                                self.scenes.push(Scene {
                                    id,
                                    name: format!("Scene {}", n),
                                    layers: Vec::new(),
                                });
                            }
                        });
                    });
                    ui.separator();
                    ui.spacing_mut().item_spacing.y = 4.0;

                    let mut switch_to = None;
                    egui::ScrollArea::vertical()
                        .id_salt("scenes_scroll")
                        .max_height((inner_h - 30.0).max(80.0))
                        .show(ui, |ui| {
                            for (idx, scene) in self.scenes.iter().enumerate() {
                                let hotkey = format!("F{}", idx + 1);
                                let selected = idx == self.active_scene;
                                if widgets::scene_row(ui, &scene.name, &hotkey, selected).clicked()
                                {
                                    switch_to = Some(idx);
                                }
                            }
                        });
                    if let Some(idx) = switch_to
                        && idx != self.active_scene
                    {
                        self.active_scene = idx;
                        self.selected_layer_id = self
                            .scenes
                            .get(idx)
                            .and_then(|s| s.layers.last().map(|l| l.id));
                        self.sync_scene_captures();
                    }
                });
            },
        );
    }

    fn draw_sources_dock(&mut self, ui: &mut egui::Ui, rect: Rect) {
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
            |ui| {
                ui.set_clip_rect(rect);
                theme::dock_frame().show(ui, |ui| {
                    let inner_w = (rect.width() - 22.0).max(40.0);
                    let inner_h = (rect.height() - 22.0).max(100.0);
                    ui.set_min_size(egui::vec2(inner_w, inner_h));
                    ui.set_max_width(inner_w);

                    let mut remove_selected = false;
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("SOURCES")
                                .strong()
                                .size(11.0)
                                .color(theme::MUTED),
                        );
                        if inner_w >= 145.0 {
                            ui.label(
                                RichText::new(self.active_canvas.short_label())
                                    .monospace()
                                    .strong()
                                    .size(10.0)
                                    .color(theme::INK),
                            );
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if widgets::icon_button(ui, IconKind::Minus, "Remove Selected Source")
                                .clicked()
                            {
                                remove_selected = true;
                            }
                            let add_btn = widgets::icon_button(
                                ui,
                                IconKind::Plus,
                                "Add Source (Display, Game Window, Web Overlay, Image)",
                            );
                            if self.add_source_return_focus {
                                add_btn.request_focus();
                                self.add_source_return_focus = false;
                            }
                            if add_btn.clicked() {
                                self.open_add_source_modal();
                            }
                        });
                    });
                    ui.separator();

                    let mut pending_action: Option<SourceRowAction> = None;
                    let mut needs_sync = false;

                    if remove_selected
                        && let Some(sel_id) = self.selected_layer_id
                    {
                        pending_action = Some(SourceRowAction::Remove(sel_id));
                    }

                    // Escape cancels an active source row drag cleanly
                    if self.source_drag_id.is_some()
                        && ui.input(|i| i.key_pressed(egui::Key::Escape))
                    {
                        self.source_drag_id = None;
                    }

                    let scroll_h = (inner_h - 30.0).max(80.0);
                    let active_canvas = self.active_canvas;
                    let mut row_rects: Vec<(usize, u64, Rect, String)> = Vec::new();
                    let pointer_pos = ui.ctx().pointer_interact_pos();
                    let pointer_released = ui.input(|i| i.pointer.any_released());

                    egui::ScrollArea::vertical()
                        .id_salt("sources_scroll")
                        .max_height(scroll_h)
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 4.0;
                            if let Some(scene) = self.scenes.get_mut(self.active_scene) {
                                let layer_count = scene.layers.len();
                                // Display frontmost layer first (OBS / Photoshop layer order)
                                for vec_idx in (0..layer_count).rev() {
                                    let layer = &mut scene.layers[vec_idx];
                                    let layer_id = layer.id;
                                    let layer_name = layer.name.clone();
                                    let icon = match layer.kind {
                                        LayerKind::DisplayCapture { .. } => IconKind::Monitor,
                                        LayerKind::WindowCapture { .. } => IconKind::Camera,
                                        LayerKind::ImageOverlay { .. } => IconKind::Image,
                                        LayerKind::TextOverlay { .. } => IconKind::Text,
                                        LayerKind::WebOverlay { .. } => IconKind::Globe,
                                        LayerKind::SolidColor { .. } => IconKind::Bolt,
                                    };
                                    let was_visible = layer.visible_for(active_canvas);
                                    let mut vis = was_visible;
                                    let is_selected = self.selected_layer_id == Some(layer_id);
                                    let is_locked = layer.locked;
                                    let cur_fit = layer.transform_for(active_canvas).fit_mode;
                                    let resp = widgets::source_row(
                                        ui,
                                        icon,
                                        &layer_name,
                                        is_selected,
                                        &mut vis,
                                        &mut layer.locked,
                                    )
                                    .on_hover_text("Drag to reorder layers or right-click for options");

                                    row_rects.push((vec_idx, layer_id, resp.rect, layer_name.clone()));

                                    if resp.clicked() || resp.secondary_clicked() {
                                        self.selected_layer_id = Some(layer_id);
                                    }
                                    if resp.drag_started() {
                                        self.selected_layer_id = Some(layer_id);
                                        self.source_drag_id = Some(layer_id);
                                    }
                                    if vis != was_visible {
                                        *layer.visible_mut_for(active_canvas) = vis;
                                        self.canvas_dirty = true;
                                        needs_sync = true;
                                    }

                                    // Right-click context menu for natural layering & transform actions
                                    let is_top = vec_idx + 1 >= layer_count;
                                    let is_bottom = vec_idx == 0;
                                    resp.context_menu(|ui| {
                                        ui.set_min_width(168.0);
                                        ui.label(
                                            RichText::new(&layer_name)
                                                .strong()
                                                .size(11.0)
                                                .color(theme::MUTED),
                                        );
                                        ui.separator();
                                        if ui
                                            .add_enabled(
                                                !is_top,
                                                egui::Button::new("Bring to Front"),
                                            )
                                            .clicked()
                                        {
                                            pending_action =
                                                Some(SourceRowAction::BringToFront(vec_idx));
                                            ui.close();
                                        }
                                        if ui
                                            .add_enabled(!is_top, egui::Button::new("Move Up"))
                                            .clicked()
                                        {
                                            pending_action = Some(SourceRowAction::MoveUp(vec_idx));
                                            ui.close();
                                        }
                                        if ui
                                            .add_enabled(!is_bottom, egui::Button::new("Move Down"))
                                            .clicked()
                                        {
                                            pending_action =
                                                Some(SourceRowAction::MoveDown(vec_idx));
                                            ui.close();
                                        }
                                        if ui
                                            .add_enabled(
                                                !is_bottom,
                                                egui::Button::new("Send to Back"),
                                            )
                                            .clicked()
                                        {
                                            pending_action =
                                                Some(SourceRowAction::SendToBack(vec_idx));
                                            ui.close();
                                        }
                                        ui.separator();
                                        if ui.button("Fit Full Screen").clicked() {
                                            pending_action =
                                                Some(SourceRowAction::FitFull(layer_id));
                                            ui.close();
                                        }
                                        for &(lbl, mode) in &[
                                            ("Frame: Fill (Crop)", LayerFitMode::Cover),
                                            ("Frame: Fit (Full)", LayerFitMode::Contain),
                                            ("Frame: Stretch", LayerFitMode::Stretch),
                                        ] {
                                            if ui.selectable_label(cur_fit == mode, lbl).clicked() {
                                                pending_action =
                                                    Some(SourceRowAction::SetFitMode(layer_id, mode));
                                                ui.close();
                                            }
                                        }
                                        ui.separator();
                                        if ui
                                            .button(if is_locked {
                                                "Unlock Source"
                                            } else {
                                                "Lock Source"
                                            })
                                            .clicked()
                                        {
                                            pending_action =
                                                Some(SourceRowAction::ToggleLock(layer_id));
                                            ui.close();
                                        }
                                        if ui
                                            .button(if vis { "Hide Source" } else { "Show Source" })
                                            .clicked()
                                        {
                                            pending_action =
                                                Some(SourceRowAction::ToggleVisible(layer_id));
                                            ui.close();
                                        }
                                        ui.separator();
                                        if ui
                                            .button(
                                                RichText::new("Remove Source").color(theme::LIVE),
                                            )
                                            .clicked()
                                        {
                                            pending_action =
                                                Some(SourceRowAction::Remove(layer_id));
                                            ui.close();
                                        }
                                    });
                                }
                                if scene.layers.is_empty() {
                                    ui.label(
                                        RichText::new("No sources — click + to add")
                                            .size(12.0)
                                            .color(theme::MUTED),
                                    );
                                }
                            }
                        });

                    // Handle live drag-to-reorder drop indicator & commit
                    if let Some(drag_id) = self.source_drag_id {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                        if let Some((from_pos, &(from_vec_idx, _, _, ref drag_name))) = row_rects
                            .iter()
                            .enumerate()
                            .find(|(_, (_, id, _, _))| *id == drag_id)
                            && let Some(ptr) = pointer_pos
                        {
                            // Determine display-slot target index (0 = topmost, len = bottommost)
                            let mut target_display_slot = row_rects.len();
                            let mut indicator_y = row_rects
                                .last()
                                .map(|(_, _, r, _)| r.bottom() + 2.0)
                                .unwrap_or(rect.top() + 36.0);
                            for (disp_i, (_, _, r, _)) in row_rects.iter().enumerate() {
                                if ptr.y < r.center().y {
                                    target_display_slot = disp_i;
                                    indicator_y = r.top() - 2.0;
                                    break;
                                }
                            }

                            // Paint crisp 2px monochrome insertion bar + end dots
                            let p = ui.painter();
                            let bar_l = rect.left() + 14.0;
                            let bar_r = rect.right() - 14.0;
                            p.hline(bar_l..=bar_r, indicator_y, Stroke::new(2.0, theme::ACCENT));
                            p.circle_filled(Pos2::new(bar_l, indicator_y), 3.0, theme::ACCENT);
                            p.circle_filled(Pos2::new(bar_r, indicator_y), 3.0, theme::ACCENT);

                            // Floating ghost label near pointer
                            let fg = ui.ctx().layer_painter(egui::LayerId::new(
                                egui::Order::Tooltip,
                                egui::Id::unique("source_drag_ghost"),
                            ));
                            let pill_w = (drag_name.len() as f32 * 6.8 + 24.0).clamp(90.0, 210.0);
                            let pill = Rect::from_min_size(
                                Pos2::new(ptr.x + 12.0, ptr.y - 12.0),
                                egui::vec2(pill_w, 24.0),
                            );
                            fg.rect_filled(
                                pill,
                                CornerRadius::same(6),
                                Color32::from_rgba_unmultiplied(16, 16, 19, 238),
                            );
                            fg.rect_stroke(
                                pill,
                                CornerRadius::same(6),
                                Stroke::new(1.0, theme::ACCENT),
                                StrokeKind::Inside,
                            );
                            fg.text(
                                pill.center(),
                                egui::Align2::CENTER_CENTER,
                                drag_name,
                                egui::FontId::proportional(11.0),
                                theme::INK,
                            );

                            if pointer_released {
                                // Convert display slot (front=0) back to `scene.layers` index (back=0)
                                let n = row_rects.len();
                                let new_disp_idx = if target_display_slot > from_pos {
                                    (target_display_slot - 1).min(n - 1)
                                } else {
                                    target_display_slot.min(n - 1)
                                };
                                let to_vec_idx = (n - 1).saturating_sub(new_disp_idx);
                                if to_vec_idx != from_vec_idx {
                                    pending_action = Some(SourceRowAction::Reorder {
                                        from: from_vec_idx,
                                        to: to_vec_idx,
                                    });
                                }
                                self.source_drag_id = None;
                            }
                        } else if pointer_released {
                            self.source_drag_id = None;
                        }
                    }

                    if let Some(action) = pending_action {
                        self.apply_source_row_action(action, &mut needs_sync);
                    }
                    if needs_sync {
                        self.sync_scene_captures();
                        self.sync_gpu_direct_streams();
                        let _ = self.save_studio_config();
                    }
                });
            },
        );
    }

    fn apply_source_row_action(&mut self, action: SourceRowAction, needs_sync: &mut bool) {
        let active_canvas = self.active_canvas;
        match action {
            SourceRowAction::BringToFront(idx) => {
                if let Some(scene) = self.scenes.get_mut(self.active_scene)
                    && scene.move_layer_to_front(idx).is_some()
                {
                    self.canvas_dirty = true;
                    *needs_sync = true;
                }
            }
            SourceRowAction::MoveUp(idx) => {
                if let Some(scene) = self.scenes.get_mut(self.active_scene)
                    && scene.move_layer_up(idx).is_some()
                {
                    self.canvas_dirty = true;
                    *needs_sync = true;
                }
            }
            SourceRowAction::MoveDown(idx) => {
                if let Some(scene) = self.scenes.get_mut(self.active_scene)
                    && scene.move_layer_down(idx).is_some()
                {
                    self.canvas_dirty = true;
                    *needs_sync = true;
                }
            }
            SourceRowAction::SendToBack(idx) => {
                if let Some(scene) = self.scenes.get_mut(self.active_scene)
                    && scene.move_layer_to_back(idx).is_some()
                {
                    self.canvas_dirty = true;
                    *needs_sync = true;
                }
            }
            SourceRowAction::Reorder { from, to } => {
                if let Some(scene) = self.scenes.get_mut(self.active_scene)
                    && scene.reorder_layer(from, to)
                {
                    self.canvas_dirty = true;
                    *needs_sync = true;
                }
            }
            SourceRowAction::FitFull(layer_id) => {
                if let Some(scene) = self.scenes.get_mut(self.active_scene)
                    && let Some(layer) = scene.layers.iter_mut().find(|l| l.id == layer_id)
                {
                    *layer.transform_mut_for(active_canvas) =
                        if active_canvas == CanvasTarget::Landscape {
                            LayerTransform::fullscreen_stretch()
                        } else {
                            LayerTransform::fullscreen()
                        };
                    self.canvas_dirty = true;
                    *needs_sync = true;
                }
            }
            SourceRowAction::SetFitMode(layer_id, mode) => {
                if let Some(scene) = self.scenes.get_mut(self.active_scene)
                    && let Some(layer) = scene.layers.iter_mut().find(|l| l.id == layer_id)
                {
                    layer.transform_mut_for(active_canvas).fit_mode = mode;
                    self.canvas_dirty = true;
                    *needs_sync = true;
                }
            }
            SourceRowAction::ToggleLock(layer_id) => {
                if let Some(scene) = self.scenes.get_mut(self.active_scene)
                    && let Some(layer) = scene.layers.iter_mut().find(|l| l.id == layer_id)
                {
                    layer.locked = !layer.locked;
                    *needs_sync = true;
                }
            }
            SourceRowAction::ToggleVisible(layer_id) => {
                if let Some(scene) = self.scenes.get_mut(self.active_scene)
                    && let Some(layer) = scene.layers.iter_mut().find(|l| l.id == layer_id)
                {
                    let cur = layer.visible_for(active_canvas);
                    *layer.visible_mut_for(active_canvas) = !cur;
                    self.canvas_dirty = true;
                    *needs_sync = true;
                }
            }
            SourceRowAction::Remove(layer_id) => {
                self.remove_layer_by_id(layer_id);
                *needs_sync = true;
            }
        }
    }

    fn draw_audio_dock(&mut self, ui: &mut egui::Ui, rect: Rect) {
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
            |ui| {
                ui.set_clip_rect(rect);
                theme::dock_frame().show(ui, |ui| {
                    let inner_w = (rect.width() - 22.0).max(40.0);
                    let inner_h = (rect.height() - 22.0).max(100.0);
                    ui.set_min_size(egui::vec2(inner_w, inner_h));
                    ui.set_max_width(inner_w);

                    ui.horizontal(|ui| {
                        let audio_title = if inner_w < 210.0 {
                            "AUDIO"
                        } else {
                            "AUDIO MIXER"
                        };
                        ui.label(
                            RichText::new(audio_title)
                                .strong()
                                .size(11.0)
                                .color(theme::MUTED),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .small_button("+ Audio")
                                .on_hover_text("Add another desktop/output audio track")
                                .clicked()
                            {
                                let count = self
                                    .audio_tracks
                                    .iter()
                                    .filter(|t| t.kind == AudioDeviceKind::OutputLoopback)
                                    .count()
                                    + 1;
                                let id = self.next_track_id;
                                self.next_track_id += 1;
                                let track = AudioTrackUi {
                                    id,
                                    label: format!("Audio Output {}", count),
                                    kind: AudioDeviceKind::OutputLoopback,
                                    selected_device_id: None,
                                    volume: 0.85,
                                    muted: false,
                                    noise_gate: false,
                                    smoothed_meter: 0.0,
                                };
                                if let Some(mixer) = &self.audio_mixer {
                                    mixer.add_track(
                                        track.id,
                                        track.kind,
                                        None,
                                        track.volume,
                                        track.noise_gate,
                                    );
                                }
                                self.audio_tracks.push(track);
                            }
                            if ui
                                .small_button("+ Mic")
                                .on_hover_text("Add another microphone input track")
                                .clicked()
                            {
                                let count = self
                                    .audio_tracks
                                    .iter()
                                    .filter(|t| t.kind == AudioDeviceKind::InputMic)
                                    .count()
                                    + 1;
                                let id = self.next_track_id;
                                self.next_track_id += 1;
                                let track = AudioTrackUi {
                                    id,
                                    label: format!("Microphone {}", count),
                                    kind: AudioDeviceKind::InputMic,
                                    selected_device_id: None,
                                    volume: 0.90,
                                    muted: false,
                                    noise_gate: true,
                                    smoothed_meter: 0.0,
                                };
                                if let Some(mixer) = &self.audio_mixer {
                                    mixer.add_track(
                                        track.id,
                                        track.kind,
                                        None,
                                        track.volume,
                                        track.noise_gate,
                                    );
                                }
                                self.audio_tracks.push(track);
                            }
                        });
                    });
                    ui.separator();

                    widgets::master_meter_bar(ui, self.master_meter);
                    ui.add_space(4.0);

                    let mut remove_idx: Option<usize> = None;
                    let scroll_h = (inner_h - 48.0).max(80.0);
                    egui::ScrollArea::vertical()
                        .id_salt("audio_mixer_scroll")
                        .max_height(scroll_h)
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 4.0;
                            let can_remove_any = self.audio_tracks.len() > 1;

                            for (idx, track) in self.audio_tracks.iter_mut().enumerate() {
                                let icon = match track.kind {
                                    AudioDeviceKind::OutputLoopback => IconKind::Speaker,
                                    AudioDeviceKind::InputMic => IconKind::Mic,
                                };

                                let prev_vol = track.volume;
                                let prev_muted = track.muted;

                                if widgets::audio_channel_controls(
                                    ui,
                                    icon,
                                    &track.label,
                                    &mut track.volume,
                                    &mut track.muted,
                                    track.smoothed_meter,
                                    can_remove_any && idx >= 2,
                                ) {
                                    remove_idx = Some(idx);
                                }

                                if let Some(mixer) = &self.audio_mixer {
                                    if (track.volume - prev_vol).abs() > 1e-4 {
                                        mixer.set_track_volume(track.id, track.volume);
                                    }
                                    if track.muted != prev_muted {
                                        mixer.set_track_muted(track.id, track.muted);
                                    }
                                }

                                let devices = match track.kind {
                                    AudioDeviceKind::OutputLoopback => &self.output_devices,
                                    AudioDeviceKind::InputMic => &self.input_devices,
                                };
                                let selected_label = match &track.selected_device_id {
                                    None => "System Default".to_owned(),
                                    Some(id) => devices
                                        .iter()
                                        .find(|d| &d.id == id)
                                        .map(|d| d.name.clone())
                                        .unwrap_or_else(|| "Selected Device".to_owned()),
                                };

                                let mut changed = false;
                                let is_mic = track.kind == AudioDeviceKind::InputMic;
                                let max_chars = if is_mic { 22 } else { 30 };
                                let short_label: String =
                                    if selected_label.chars().count() > max_chars {
                                        let mut s: String = selected_label
                                            .chars()
                                            .take(max_chars.saturating_sub(3))
                                            .collect();
                                        s.push_str("...");
                                        s
                                    } else {
                                        selected_label
                                    };
                                ui.horizontal(|ui| {
                                    let combo_w = if is_mic {
                                        (inner_w - 58.0).max(80.0)
                                    } else {
                                        (inner_w - 6.0).max(100.0)
                                    };
                                    egui::ComboBox::from_id_salt(("audio_dev", track.id))
                                        .width(combo_w)
                                        .truncate()
                                        .selected_text(
                                            RichText::new(short_label)
                                                .size(11.0)
                                                .color(theme::MUTED),
                                        )
                                        .show_ui(ui, |ui| {
                                            if ui
                                                .selectable_value(
                                                    &mut track.selected_device_id,
                                                    None,
                                                    "System Default",
                                                )
                                                .changed()
                                            {
                                                changed = true;
                                            }
                                            for dev in devices {
                                                if ui
                                                    .selectable_value(
                                                        &mut track.selected_device_id,
                                                        Some(dev.id.clone()),
                                                        &dev.name,
                                                    )
                                                    .changed()
                                                {
                                                    changed = true;
                                                }
                                            }
                                        });

                                    if is_mic {
                                        let gate_btn = egui::Button::new(
                                            RichText::new("Gate").size(10.5).color(
                                                if track.noise_gate {
                                                    theme::OK
                                                } else {
                                                    theme::MUTED
                                                },
                                            ),
                                        )
                                        .stroke(Stroke::new(
                                            1.0,
                                            if track.noise_gate {
                                                theme::OK
                                            } else {
                                                theme::LINE
                                            },
                                        ));
                                        if ui
                                            .add(gate_btn)
                                            .on_hover_text(
                                                "Noise Gate (-38 dB): silences background fan & keyboard noise",
                                            )
                                            .clicked()
                                        {
                                            track.noise_gate = !track.noise_gate;
                                            if let Some(mixer) = &self.audio_mixer {
                                                mixer.set_track_noise_gate(
                                                    track.id,
                                                    track.noise_gate,
                                                );
                                            }
                                        }
                                    }
                                });
                                if changed && let Some(mixer) = &self.audio_mixer {
                                    mixer.add_track(
                                        track.id,
                                        track.kind,
                                        track.selected_device_id.clone(),
                                        track.volume,
                                        track.noise_gate,
                                    );
                                    if track.muted {
                                        mixer.set_track_muted(track.id, true);
                                    }
                                }
                                ui.add_space(4.0);
                            }
                        });

                    if let Some(idx) = remove_idx {
                        let removed = self.audio_tracks.remove(idx);
                        if let Some(mixer) = &self.audio_mixer {
                            mixer.remove_track(removed.id);
                        }
                    }
                });
            },
        );
    }

    fn draw_controls_dock(&mut self, ui: &mut egui::Ui, rect: Rect) {
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
            |ui| {
                ui.set_clip_rect(rect);
                theme::dock_frame().show(ui, |ui| {
                    let inner_w = (rect.width() - 22.0).max(40.0);
                    let inner_h = (rect.height() - 22.0).max(100.0);
                    ui.set_min_size(egui::vec2(inner_w, inner_h));
                    ui.set_max_width(inner_w);

                    ui.label(
                        RichText::new("CONTROLS")
                            .strong()
                            .size(11.0)
                            .color(theme::MUTED),
                    );
                    ui.separator();
                    ui.spacing_mut().item_spacing.y = 4.0;

                    // 1. Multi-Stream RTMP/RTMPS (Start Stream / Private Test Stream / Stop)
                    let is_streaming = self.is_streaming();
                    if is_streaming {
                        let mut secs_total = 0u32;
                        for sess in [
                            self.stream_session_landscape.as_ref(),
                            self.stream_session_vertical.as_ref(),
                        ]
                        .into_iter()
                        .flatten()
                        {
                            secs_total = secs_total.max(sess.stats().elapsed_secs as u32);
                        }
                        let stop_label = if self.test_stream_active {
                            format!(
                                "Stop Test Stream · {:02}:{:02}",
                                secs_total / 60,
                                secs_total % 60
                            )
                        } else {
                            format!(
                                "End Stream · {:02}:{:02}",
                                secs_total / 60,
                                secs_total % 60
                            )
                        };
                        if widgets::studio_button(
                            ui,
                            &stop_label,
                            None,
                            StudioButtonStyle::Danger,
                            25.0,
                        )
                        .clicked()
                        {
                            self.stop_stream();
                        }
                    } else {
                        let mut open_go_live = false;
                        let mut run_private_test = false;
                        ui.horizontal(|ui| {
                            let gap_x = 5.0;
                            ui.spacing_mut().item_spacing.x = gap_x;
                            let test_w = (inner_w * 0.30).clamp(44.0, 56.0);
                            let go_w = (inner_w - test_w - gap_x).max(40.0);
                            let go_label = if go_w < 92.0 { "Stream" } else { "Start Stream" };
                            ui.allocate_ui(egui::vec2(go_w, 25.0), |ui| {
                                if widgets::studio_button(
                                    ui,
                                    go_label,
                                    None,
                                    StudioButtonStyle::Primary,
                                    25.0,
                                )
                                .clicked()
                                {
                                    open_go_live = true;
                                }
                            });
                            ui.allocate_ui(egui::vec2(test_w, 25.0), |ui| {
                                if widgets::studio_button(
                                    ui,
                                    "Test",
                                    None,
                                    StudioButtonStyle::Subtle,
                                    25.0,
                                )
                                .on_hover_text(
                                    "Private Test Stream: runs full GPU-Direct NVENC + audio load to test game FPS & input delay without going public or creating VODs",
                                )
                                .clicked()
                                {
                                    run_private_test = true;
                                }
                            });
                        });
                        if open_go_live {
                            self.open_go_live_modal();
                        } else if run_private_test {
                            self.start_test_stream();
                        }
                    }

                    // 2. Hardware Local Recording
                    let is_recording = self.recording_session.is_some();
                    let rec_label = if let Some(rec) = &self.recording_session {
                        let secs_total = rec.stats().elapsed_secs as u32;
                        format!(
                            "Stop Recording · {:02}:{:02}",
                            secs_total / 60,
                            secs_total % 60
                        )
                    } else {
                        "Start Recording".to_owned()
                    };
                    if widgets::studio_button(
                        ui,
                        &rec_label,
                        None,
                        if is_recording {
                            StudioButtonStyle::Danger
                        } else {
                            StudioButtonStyle::Subtle
                        },
                        24.0,
                    )
                    .clicked()
                    {
                        if is_recording {
                            self.stop_recording();
                        } else {
                            self.start_recording();
                        }
                    }

                    // 3. Save Last 30s Instant Clip
                    if let Some(rep) = &self.replay_session {
                        let secs = (rep.stats().elapsed_secs as u32).min(30);
                        let mut do_save = false;
                        let mut do_off = false;
                        ui.horizontal(|ui| {
                            let gap_x = 5.0;
                            ui.spacing_mut().item_spacing.x = gap_x;
                            let off_w = 34.0;
                            let save_w = (inner_w - off_w - gap_x).max(40.0);
                            ui.allocate_ui(egui::vec2(save_w, 24.0), |ui| {
                                if widgets::studio_button(
                                    ui,
                                    &format!("Save Last 30s ({}s)", secs),
                                    None,
                                    StudioButtonStyle::ActiveWarn,
                                    24.0,
                                )
                                .clicked()
                                {
                                    do_save = true;
                                }
                            });
                            ui.allocate_ui(egui::vec2(off_w, 24.0), |ui| {
                                if widgets::studio_button(
                                    ui,
                                    "Off",
                                    None,
                                    StudioButtonStyle::Subtle,
                                    24.0,
                                )
                                .clicked()
                                {
                                    do_off = true;
                                }
                            });
                        });
                        if do_save {
                            self.save_replay_clip();
                        } else if do_off {
                            self.stop_replay_buffer_discard();
                            self.toast("Save Last 30s turned off");
                        }
                    } else if widgets::studio_button(
                        ui,
                        "Enable Save Last 30s",
                        None,
                        StudioButtonStyle::Subtle,
                        24.0,
                    )
                    .clicked()
                    {
                        self.arm_replay_buffer();
                    }

                    // 4. Capture Preview Toggle
                    let capturing = self.capturing_enabled;
                    if widgets::studio_button(
                        ui,
                        if capturing {
                            "Stop Capture"
                        } else {
                            "Start Capture"
                        },
                        None,
                        if capturing {
                            StudioButtonStyle::Danger
                        } else {
                            StudioButtonStyle::Subtle
                        },
                        24.0,
                    )
                    .clicked()
                    {
                        if capturing {
                            self.stop_capture();
                        } else {
                            self.start_capture();
                        }
                    }

                    // 5. Settings (Multi-Stream + Unified Chat)
                    if widgets::studio_button(
                        ui,
                        "Settings",
                        Some(IconKind::Gear),
                        StudioButtonStyle::Subtle,
                        24.0,
                    )
                    .clicked()
                    {
                        self.show_settings_modal = true;
                    }
                });
            },
        );
    }
}
