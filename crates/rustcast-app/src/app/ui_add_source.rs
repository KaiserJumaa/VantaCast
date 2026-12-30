//! Add Source modal sheet (Display / Game Window capture with live thumbnails, Web Extension Overlays, Image Overlays).

use super::{AddSourceTab, RustCastApp, ThumbKey};
use crate::icons::IconKind;
use crate::layout;
use crate::theme;
use crate::widgets::{self, StudioButtonStyle};
use eframe::egui::{self, Color32, CornerRadius, Pos2, RichText, Stroke};
use rustcast_capture::{list_monitors, list_windows};
use rustcast_core::{Layer, LayerKind, LayerTransform};
use rustcast_encode::GpuOverlayUpload;
use rustcast_extensions::validate_overlay_url;
use std::path::Path;

impl RustCastApp {
    pub(super) fn draw_add_source_modal(&mut self, ctx: &egui::Context) {
        let anim_t = self.add_source_open_spring.value.clamp(0.0, 1.0);
        if !self.show_add_source_modal && anim_t <= 0.01 {
            return;
        }

        let interactive = self.show_add_source_modal && !self.add_source_submitted;

        // Global Esc dismissal while modal is open (restores focus to '+' opener)
        if interactive && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.close_add_source_modal(true);
            return;
        }

        let vp = ctx.content_rect();
        let [modal_w, modal_h] = layout::compute_add_source_modal_size([vp.width(), vp.height()]);
        let slide_y = if self.reduced_motion {
            0.0
        } else {
            (1.0 - anim_t) * 18.0
        };

        // 1. Dimmed anchored backdrop scrim strictly BELOW the Foreground sheet (Order::Middle < Order::Foreground)
        let mut backdrop_dismissed = false;
        let scrim_alpha = (165.0 * anim_t).round() as u8;
        egui::Area::new(egui::Id::unique("add_source_backdrop_scrim"))
            .order(egui::Order::Middle)
            .fixed_pos(vp.min)
            .interactable(interactive)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(vp.size(), egui::Sense::click());
                ui.painter().rect_filled(
                    rect,
                    0.0,
                    Color32::from_rgba_unmultiplied(0, 0, 0, scrim_alpha),
                );
                if interactive && resp.clicked() {
                    backdrop_dismissed = true;
                }
            });

        if backdrop_dismissed {
            self.close_add_source_modal(true);
            return;
        }

        let mut close_clicked = false;
        let mut added_layer: Option<Layer> = None;
        let mut load_img_request: Option<(u64, String)> = None;
        let mut load_text_request: Option<(u64, String, u32, [u8; 3], bool, bool)> = None;
        let mut refresh_previews = false;
        let mut next_id = self.next_id;
        let mut alloc = || {
            let id = next_id;
            next_id += 1;
            id
        };

        let sheet_center = Pos2::new(vp.center().x, vp.center().y + slide_y);
        let sheet_pos = Pos2::new(
            (sheet_center.x - modal_w * 0.5).max(vp.left() + 12.0),
            (sheet_center.y - modal_h * 0.5).max(vp.top() + 12.0),
        );

        let surface_alpha = (255.0 * anim_t).round().clamp(0.0, 255.0) as u8;
        let sheet_fill = Color32::from_rgba_unmultiplied(
            theme::SURFACE.r(),
            theme::SURFACE.g(),
            theme::SURFACE.b(),
            surface_alpha,
        );
        let sheet_border = Color32::from_rgba_unmultiplied(
            theme::LINE.r(),
            theme::LINE.g(),
            theme::LINE.b(),
            surface_alpha,
        );

        // 2. Strictly bounded, centered anchored modal sheet (adapted from Linear 1379141033)
        egui::Area::new(egui::Id::unique("add_source_sheet_v2"))
            .order(egui::Order::Foreground)
            .fixed_pos(sheet_pos)
            .interactable(interactive)
            .show(ctx, |ui| {
                ui.multiply_opacity(anim_t);
                egui::Frame::new()
                    .fill(sheet_fill)
                    .stroke(Stroke::new(1.0, sheet_border))
                    .corner_radius(CornerRadius::same(12))
                    .shadow(egui::Shadow {
                        offset: [0, 12],
                        blur: 30,
                        spread: 2,
                        color: Color32::from_rgba_unmultiplied(0, 0, 0, (150.0 * anim_t) as u8),
                    })
                    .inner_margin(egui::Margin::same(14))
                    .show(ui, |ui| {
                        let inner_w = (modal_w - 28.0).max(260.0);
                        let inner_h = (modal_h - 28.0).max(260.0);
                        ui.set_min_size(egui::vec2(inner_w, inner_h));
                        ui.set_max_size(egui::vec2(inner_w, inner_h));

                        // Fixed non-scrolling header (Linear 1379141033: Title left, Close right)
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Add Source to Active Scene")
                                    .strong()
                                    .size(14.5)
                                    .color(theme::INK),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .add_sized(
                                            egui::vec2(64.0, 28.0),
                                            egui::Button::new(
                                                RichText::new("Close")
                                                    .size(12.0)
                                                    .color(theme::MUTED),
                                            ),
                                        )
                                        .on_hover_text("Close (Esc)")
                                        .clicked()
                                    {
                                        close_clicked = true;
                                    }
                                    if self.add_source_tab == AddSourceTab::Capture
                                        && ui
                                            .add_sized(
                                                egui::vec2(76.0, 28.0),
                                                egui::Button::new(
                                                    RichText::new("Refresh")
                                                        .size(12.0)
                                                        .color(theme::INK),
                                                ),
                                            )
                                            .clicked()
                                    {
                                        refresh_previews = true;
                                    }
                                },
                            );
                        });
                        ui.add_space(6.0);

                        // Category segmented control (Edits 1125356806 sliding spring pill)
                        ui.horizontal(|ui| {
                            if let Some(tab_idx) = widgets::segmented_control(
                                ui,
                                "add_source_tabs",
                                None,
                                &["Capture", "Web Overlay", "Image", "Text"],
                                self.add_source_tab.index(),
                                self.add_source_tab_spring.value,
                                30.0,
                                78.0,
                            ) {
                                self.add_source_tab = AddSourceTab::from_index(tab_idx);
                                self.add_source_tab_spring
                                    .set_target(tab_idx as f32, self.reduced_motion);
                                self.add_source_focus_idx = 0;
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.add_space(6.0);
                                    ui.label(
                                        RichText::new("Arrows · Enter · Esc")
                                            .monospace()
                                            .size(10.5)
                                            .color(theme::MUTED),
                                    );
                                },
                            );
                        });
                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(4.0);

                        match self.add_source_tab {
                            AddSourceTab::Capture => {
                                // Inline search input (Linear 1379141033: preserves caret & query across layout)
                                let mut search_focused = false;
                                ui.horizontal(|ui| {
                                    let clear_w = if self.add_source_search.is_empty() {
                                        0.0
                                    } else {
                                        56.0
                                    };
                                    let edit_w = (inner_w - clear_w - 8.0).max(160.0);
                                    let search_resp = ui.add_sized(
                                        egui::vec2(edit_w, 30.0),
                                        egui::TextEdit::singleline(&mut self.add_source_search)
                                            .hint_text("Filter displays, games, or open windows..."),
                                    );
                                    if self.add_source_just_opened {
                                        search_resp.request_focus();
                                        self.add_source_just_opened = false;
                                    }
                                    search_focused = search_resp.has_focus();
                                    if !self.add_source_search.is_empty()
                                        && ui
                                            .add_sized(
                                                egui::vec2(48.0, 30.0),
                                                egui::Button::new("Clear"),
                                            )
                                            .clicked()
                                    {
                                        self.add_source_search.clear();
                                        self.add_source_focus_idx = 0;
                                    }
                                });
                                ui.add_space(6.0);

                                let query = self.add_source_search.trim().to_lowercase();
                                let filtered_monitors: Vec<usize> = self
                                    .monitors
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, m)| {
                                        query.is_empty()
                                            || m.name.to_lowercase().contains(&query)
                                    })
                                    .map(|(i, _)| i)
                                    .collect();
                                let filtered_windows: Vec<usize> = self
                                    .windows
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, w)| {
                                        query.is_empty()
                                            || w.title.to_lowercase().contains(&query)
                                            || w.process_name.to_lowercase().contains(&query)
                                    })
                                    .map(|(i, _)| i)
                                    .collect();

                                let total_items =
                                    filtered_monitors.len() + filtered_windows.len();
                                if total_items == 0 {
                                    self.add_source_focus_idx = 0;
                                } else if self.add_source_focus_idx >= total_items {
                                    self.add_source_focus_idx = total_items - 1;
                                }

                                let gap = 10.0;
                                let scroll_w = (inner_w - 10.0).max(200.0);
                                let (cols, card_w) =
                                    layout::compute_source_grid_layout(scroll_w, gap);

                                // Keyboard navigation inside the picker grid (Arrows + Enter)
                                let mut enter_activate = false;
                                if interactive && total_items > 0 {
                                    ctx.input(|i| {
                                        if i.key_pressed(egui::Key::ArrowDown) {
                                            self.add_source_focus_idx = layout::step_grid_focus(
                                                self.add_source_focus_idx,
                                                total_items,
                                                cols,
                                                layout::GridNavDir::Down,
                                            );
                                        } else if i.key_pressed(egui::Key::ArrowUp) {
                                            self.add_source_focus_idx = layout::step_grid_focus(
                                                self.add_source_focus_idx,
                                                total_items,
                                                cols,
                                                layout::GridNavDir::Up,
                                            );
                                        } else if !search_focused
                                            && i.key_pressed(egui::Key::ArrowRight)
                                        {
                                            self.add_source_focus_idx = layout::step_grid_focus(
                                                self.add_source_focus_idx,
                                                total_items,
                                                cols,
                                                layout::GridNavDir::Right,
                                            );
                                        } else if !search_focused
                                            && i.key_pressed(egui::Key::ArrowLeft)
                                        {
                                            self.add_source_focus_idx = layout::step_grid_focus(
                                                self.add_source_focus_idx,
                                                total_items,
                                                cols,
                                                layout::GridNavDir::Left,
                                            );
                                        } else if i.key_pressed(egui::Key::Enter) {
                                            enter_activate = true;
                                        }
                                    });
                                }

                                if enter_activate && total_items > 0 {
                                    if self.add_source_focus_idx < filtered_monitors.len() {
                                        let mon_idx =
                                            filtered_monitors[self.add_source_focus_idx];
                                        if let Some(mon) = self.monitors.get(mon_idx) {
                                            let id = alloc();
                                            added_layer = Some(Layer {
                                                id,
                                                name: mon.name.clone(),
                                                kind: LayerKind::DisplayCapture {
                                                    monitor_index: mon_idx,
                                                },
                                                transform: LayerTransform::fullscreen_stretch(),
                                                vertical_transform: None,
                                                visible: true,
                                                visible_vertical: true,
                                                locked: false,
                                            });
                                        }
                                    } else {
                                        let w_pos =
                                            self.add_source_focus_idx - filtered_monitors.len();
                                        let win_idx = filtered_windows[w_pos];
                                        if let Some(win) = self.windows.get(win_idx) {
                                            let id = alloc();
                                            added_layer = Some(Layer {
                                                id,
                                                name: win.title.clone(),
                                                kind: LayerKind::WindowCapture {
                                                    hwnd: win.hwnd,
                                                    title: win.title.clone(),
                                                },
                                                transform: LayerTransform::fullscreen_stretch(),
                                                vertical_transform: None,
                                                visible: true,
                                                visible_vertical: true,
                                                locked: false,
                                            });
                                        }
                                    }
                                }

                                let scroll_h = (ui.available_height() - 4.0).max(120.0);
                                egui::ScrollArea::vertical()
                                    .id_salt("add_source_capture_scroll_v2")
                                    .auto_shrink([false, false])
                                    .max_height(scroll_h)
                                    .show(ui, |ui| {
                                        ui.set_max_width(scroll_w);

                                        if total_items == 0 {
                                            ui.add_space(24.0);
                                            ui.vertical_centered(|ui| {
                                                ui.label(
                                                    RichText::new(
                                                        "No matching displays or open windows.",
                                                    )
                                                    .size(12.5)
                                                    .color(theme::MUTED),
                                                );
                                            });
                                        }

                                        if !filtered_monitors.is_empty() {
                                            ui.label(
                                                RichText::new("SCREENS / DISPLAYS")
                                                    .strong()
                                                    .size(11.0)
                                                    .color(theme::MUTED),
                                            );
                                            ui.add_space(4.0);
                                            for (row_idx, chunk) in
                                                filtered_monitors.chunks(cols).enumerate()
                                            {
                                                ui.horizontal(|ui| {
                                                    ui.spacing_mut().item_spacing.x = gap;
                                                    for (col_idx, &mon_idx) in
                                                        chunk.iter().enumerate()
                                                    {
                                                        let flat_idx = row_idx * cols + col_idx;
                                                        let mon = &self.monitors[mon_idx];
                                                        let (tex, loading) = self.thumb_state(
                                                            &ThumbKey::Monitor(mon_idx),
                                                        );
                                                        let sub = format!(
                                                            "{}x{} · {} Hz",
                                                            mon.width,
                                                            mon.height,
                                                            mon.refresh_rate_hz
                                                        );
                                                        let is_focused =
                                                            flat_idx == self.add_source_focus_idx;
                                                        let resp = widgets::source_preview_card(
                                                            ui,
                                                            tex,
                                                            &mon.name,
                                                            &sub,
                                                            card_w,
                                                            is_focused,
                                                            loading,
                                                        );
                                                        if resp.hovered() {
                                                            self.add_source_focus_idx = flat_idx;
                                                        }
                                                        if resp.clicked() && added_layer.is_none() {
                                                            let id = alloc();
                                                            added_layer = Some(Layer {
                                                                id,
                                                                name: mon.name.clone(),
                                                                kind: LayerKind::DisplayCapture {
                                                                    monitor_index: mon_idx,
                                                                },
                                                                transform:
                                                                    LayerTransform::fullscreen_stretch(),
                                                                vertical_transform: None,
                                                                visible: true,
                                                                visible_vertical: true,
                                                                locked: false,
                                                            });
                                                        }
                                                    }
                                                });
                                                ui.add_space(6.0);
                                            }
                                        }

                                        if !filtered_windows.is_empty() {
                                            ui.add_space(4.0);
                                            ui.label(
                                                RichText::new("GAMES & OPEN WINDOWS")
                                                    .strong()
                                                    .size(11.0)
                                                    .color(theme::MUTED),
                                            );
                                            ui.add_space(4.0);
                                            for (row_idx, chunk) in
                                                filtered_windows.chunks(cols).enumerate()
                                            {
                                                ui.horizontal(|ui| {
                                                    ui.spacing_mut().item_spacing.x = gap;
                                                    for (col_idx, &win_idx) in
                                                        chunk.iter().enumerate()
                                                    {
                                                        let flat_idx = filtered_monitors.len()
                                                            + row_idx * cols
                                                            + col_idx;
                                                        let win = &self.windows[win_idx];
                                                        let (tex, loading) = self.thumb_state(
                                                            &ThumbKey::Window(win.hwnd),
                                                        );
                                                        let sub = if win.process_name.is_empty() {
                                                            "Window".to_owned()
                                                        } else {
                                                            win.process_name.clone()
                                                        };
                                                        let is_focused =
                                                            flat_idx == self.add_source_focus_idx;
                                                        let resp = widgets::source_preview_card(
                                                            ui,
                                                            tex,
                                                            &win.title,
                                                            &sub,
                                                            card_w,
                                                            is_focused,
                                                            loading,
                                                        );
                                                        if resp.hovered() {
                                                            self.add_source_focus_idx = flat_idx;
                                                        }
                                                        if resp.clicked() && added_layer.is_none() {
                                                            let id = alloc();
                                                            added_layer = Some(Layer {
                                                                id,
                                                                name: win.title.clone(),
                                                                kind: LayerKind::WindowCapture {
                                                                    hwnd: win.hwnd,
                                                                    title: win.title.clone(),
                                                                },
                                                                transform:
                                                                    LayerTransform::fullscreen_stretch(),
                                                                vertical_transform: None,
                                                                visible: true,
                                                                visible_vertical: true,
                                                                locked: false,
                                                            });
                                                        }
                                                    }
                                                });
                                                ui.add_space(6.0);
                                            }
                                        }
                                    });
                            }
                            AddSourceTab::WebOverlay => {
                                self.add_source_just_opened = false;
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(
                                            "IMPORT EXTENSION / BROWSER OVERLAY",
                                        )
                                        .strong()
                                        .size(11.5)
                                        .color(theme::ACCENT),
                                    )
                                    .wrap(),
                                );
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(
                                            "Paste any OBS, StreamElements, or Valorant Rank Overlay URL — renders directly onto the GPU canvas with transparent alpha.",
                                        )
                                        .size(11.5)
                                        .color(theme::MUTED),
                                    )
                                    .wrap(),
                                );
                                ui.add_space(10.0);

                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Name").size(12.0).color(theme::MUTED),
                                    );
                                    ui.add_sized(
                                        egui::vec2(210.0, 28.0),
                                        egui::TextEdit::singleline(&mut self.ext_name_draft)
                                            .hint_text("Valorant Rank Overlay"),
                                    );
                                });
                                ui.add_space(6.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new("Refresh").size(12.0).color(theme::MUTED),
                                    );
                                    for &(secs, lbl) in
                                        &[(60u32, "60s"), (90, "90s (Rec)"), (180, "3 min")]
                                    {
                                        if widgets::filter_pill(
                                            ui,
                                            lbl,
                                            self.ext_refresh_draft == secs,
                                            theme::ACCENT,
                                        )
                                        .clicked()
                                        {
                                            self.ext_refresh_draft = secs;
                                        }
                                    }
                                });
                                ui.add_space(6.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new("Size").size(12.0).color(theme::MUTED),
                                    );
                                    for &(w, h, lbl) in &[
                                        (520u32, 160u32, "Rank Pill (520x160)"),
                                        (640, 360, "Widget (640x360)"),
                                        (1280, 720, "Full (1280x720)"),
                                    ] {
                                        let active = self.ext_width_draft == w
                                            && self.ext_height_draft == h;
                                        if widgets::filter_pill(ui, lbl, active, theme::ACCENT)
                                            .clicked()
                                        {
                                            self.ext_width_draft = w;
                                            self.ext_height_draft = h;
                                        }
                                    }
                                });
                                ui.add_space(10.0);
                                ui.label(
                                    RichText::new("Browser Source URL")
                                        .size(12.0)
                                        .color(theme::MUTED),
                                );
                                let url_resp = ui.add_sized(
                                    egui::vec2(inner_w - 4.0, 30.0),
                                    egui::TextEdit::singleline(&mut self.ext_url_draft)
                                        .hint_text(
                                            "https://... (OBS Browser Source / StreamElements URL)",
                                        ),
                                );
                                let submit_url = url_resp.lost_focus()
                                    && ctx.input(|i| i.key_pressed(egui::Key::Enter));
                                ui.add_space(10.0);
                                if (widgets::studio_button(
                                    ui,
                                    "Import & Connect Overlay",
                                    Some(IconKind::Globe),
                                    StudioButtonStyle::Primary,
                                    32.0,
                                )
                                .clicked()
                                    || submit_url)
                                    && added_layer.is_none()
                                {
                                    match validate_overlay_url(&self.ext_url_draft) {
                                        Ok(valid_url) => {
                                            let id = alloc();
                                            let name = if self.ext_name_draft.trim().is_empty() {
                                                "Web Extension".to_owned()
                                            } else {
                                                self.ext_name_draft.trim().to_owned()
                                            };
                                            let canvas = self.canvas_dimensions(self.active_canvas);
                                            let nw = (self.ext_width_draft as f32
                                                / canvas[0] as f32)
                                                .clamp(0.15, 1.0);
                                            let nh = (self.ext_height_draft as f32
                                                / canvas[1] as f32)
                                                .clamp(0.08, 1.0);
                                            added_layer = Some(Layer {
                                                id,
                                                name,
                                                kind: LayerKind::WebOverlay {
                                                    url: valid_url,
                                                    width: self.ext_width_draft,
                                                    height: self.ext_height_draft,
                                                    refresh_secs: self.ext_refresh_draft,
                                                },
                                                transform: LayerTransform::from_box(
                                                    0.03, 0.04, nw, nh, 1.0, 0.0,
                                                ),
                                                vertical_transform: None,
                                                visible: true,
                                                visible_vertical: true,
                                                locked: false,
                                            });
                                            self.ext_url_draft.clear();
                                        }
                                        Err(err) => {
                                            self.set_capture_notice(err.to_string(), true);
                                        }
                                    }
                                }
                            }
                            AddSourceTab::Image => {
                                self.add_source_just_opened = false;
                                ui.label(
                                    RichText::new("IMAGE OVERLAY (PNG / JPG / WEBP / BMP)")
                                        .strong()
                                        .size(11.5)
                                        .color(theme::MUTED),
                                );
                                ui.add_space(8.0);
                                let picker_open = self.image_picker_rx.is_some();
                                if widgets::studio_button(
                                    ui,
                                    if picker_open {
                                        "Waiting for File Explorer..."
                                    } else {
                                        "Choose Image from PC"
                                    },
                                    Some(IconKind::Image),
                                    StudioButtonStyle::Primary,
                                    34.0,
                                )
                                .clicked()
                                    && !picker_open
                                {
                                    self.spawn_image_file_picker(true);
                                }
                                ui.add_space(10.0);
                                ui.label(
                                    RichText::new("Or browse / paste a file path:")
                                        .size(11.5)
                                        .color(theme::MUTED),
                                );
                                ui.add_space(4.0);
                                let mut submit_img = false;
                                let mut browse_only = false;
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    let btn_w = 78.0;
                                    let add_w = 56.0;
                                    let edit_w = (inner_w - btn_w - add_w - 16.0).max(120.0);
                                    let img_resp = ui.add_sized(
                                        egui::vec2(edit_w, 30.0),
                                        egui::TextEdit::singleline(&mut self.image_path_draft)
                                            .hint_text(r"D:\path\to\logo.png"),
                                    );
                                    if img_resp.lost_focus()
                                        && ctx.input(|i| i.key_pressed(egui::Key::Enter))
                                    {
                                        submit_img = true;
                                    }
                                    if ui
                                        .add_enabled(
                                            !picker_open,
                                            egui::Button::new("Browse...")
                                                .min_size(egui::vec2(btn_w, 30.0)),
                                        )
                                        .clicked()
                                    {
                                        browse_only = true;
                                    }
                                    if ui
                                        .add_sized(egui::vec2(add_w, 30.0), egui::Button::new("Add"))
                                        .clicked()
                                    {
                                        if self.image_path_draft.trim().is_empty() {
                                            browse_only = true;
                                        } else {
                                            submit_img = true;
                                        }
                                    }
                                });
                                if browse_only && !picker_open {
                                    self.spawn_image_file_picker(
                                        self.image_path_draft.trim().is_empty(),
                                    );
                                }
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(
                                        "Tip: You can also drag and drop any PNG, JPG, or WEBP directly onto VantaCast.",
                                    )
                                    .size(11.0)
                                    .color(theme::MUTED),
                                );
                                if submit_img
                                    && !self.image_path_draft.trim().is_empty()
                                    && added_layer.is_none()
                                {
                                    let path_str = self
                                        .image_path_draft
                                        .trim()
                                        .trim_matches('"')
                                        .to_owned();
                                    let id = alloc();
                                    let fname = Path::new(&path_str)
                                        .file_name()
                                        .and_then(|s| s.to_str())
                                        .unwrap_or("Image Overlay")
                                        .to_owned();
                                    added_layer = Some(Layer {
                                        id,
                                        name: fname,
                                        kind: LayerKind::ImageOverlay {
                                            path: path_str.clone(),
                                        },
                                        transform: LayerTransform::from_box(
                                            0.72, 0.05, 0.24, 0.24, 1.0, 0.03,
                                        ),
                                        vertical_transform: None,
                                        visible: true,
                                        visible_vertical: true,
                                        locked: false,
                                    });
                                    load_img_request = Some((id, path_str));
                                }

                                ui.add_space(16.0);
                                ui.separator();
                                ui.add_space(8.0);
                                ui.label(
                                    RichText::new("SOLID CARD BACKDROP")
                                        .strong()
                                        .size(11.5)
                                        .color(theme::MUTED),
                                );
                                ui.add_space(6.0);
                                if widgets::studio_button(
                                    ui,
                                    "+ Add Accent Card Backdrop",
                                    None,
                                    StudioButtonStyle::Subtle,
                                    32.0,
                                )
                                .clicked()
                                    && added_layer.is_none()
                                {
                                    let id = alloc();
                                    added_layer = Some(Layer {
                                        id,
                                        name: "Accent Card".to_owned(),
                                        kind: LayerKind::SolidColor {
                                            rgba: [0.09, 0.13, 0.19, 0.92],
                                        },
                                        transform: LayerTransform::from_box(
                                            0.68, 0.68, 0.28, 0.26, 1.0, 0.04,
                                        ),
                                        vertical_transform: None,
                                        visible: true,
                                        visible_vertical: true,
                                        locked: false,
                                    });
                                }
                            }
                            AddSourceTab::Text => {
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new("TEXT OVERLAY (0% IN-GAME GPU COST)")
                                        .strong()
                                        .size(11.5)
                                        .color(theme::MUTED),
                                );
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(
                                        "Write a label, title, socials, or match note to place anywhere on stream. Rasterized once into VRAM — edit live anytime from the top bar.",
                                    )
                                    .size(11.5)
                                    .color(theme::MUTED),
                                );
                                ui.add_space(8.0);
                                ui.add_sized(
                                    egui::vec2(inner_w - 8.0, 96.0),
                                    egui::TextEdit::multiline(&mut self.text_overlay_draft)
                                        .hint_text("Type your text here (Enter for new line)..."),
                                );
                                ui.add_space(10.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(10.0, 6.0);
                                    ui.label(
                                        RichText::new("Font Size")
                                            .size(11.5)
                                            .color(theme::MUTED),
                                    );
                                    ui.add(
                                        egui::DragValue::new(&mut self.text_overlay_font_size)
                                            .speed(1)
                                            .range(20..=140),
                                    );

                                    ui.label(
                                        RichText::new("Color")
                                            .size(11.5)
                                            .color(theme::MUTED),
                                    );
                                    const SWATCHES: [([u8; 3], &str); 6] = [
                                        ([248, 248, 252], "White"),
                                        ([16, 16, 20], "Black"),
                                        ([83, 252, 24], "Green"),
                                        ([169, 112, 255], "Purple"),
                                        ([255, 69, 58], "Red"),
                                        ([255, 214, 10], "Gold"),
                                    ];
                                    for (rgb, name) in SWATCHES {
                                        let active = self.text_overlay_color == rgb;
                                        let (r, resp) = ui.allocate_exact_size(
                                            egui::vec2(18.0, 18.0),
                                            egui::Sense::click(),
                                        );
                                        ui.painter().circle_filled(
                                            r.center(),
                                            7.5,
                                            Color32::from_rgb(rgb[0], rgb[1], rgb[2]),
                                        );
                                        ui.painter().circle_stroke(
                                            r.center(),
                                            8.2,
                                            Stroke::new(
                                                if active { 2.0 } else { 1.0 },
                                                if active { theme::ACCENT } else { theme::LINE },
                                            ),
                                        );
                                        if resp.on_hover_text(name).clicked() {
                                            self.text_overlay_color = rgb;
                                        }
                                    }

                                    ui.checkbox(&mut self.text_overlay_shadow, "Drop Shadow");
                                    ui.checkbox(&mut self.text_overlay_bg_box, "Dark Box");
                                });

                                ui.add_space(14.0);
                                let can_add = !self.text_overlay_draft.trim().is_empty();
                                ui.add_enabled_ui(can_add, |ui| {
                                    if widgets::studio_button(
                                        ui,
                                        "+ Add Text to Scene",
                                        Some(IconKind::Text),
                                        StudioButtonStyle::Primary,
                                        34.0,
                                    )
                                    .clicked()
                                        && added_layer.is_none()
                                    {
                                        let text = self.text_overlay_draft.trim().to_owned();
                                        let first_line =
                                            text.lines().next().unwrap_or(&text).trim();
                                        let short: String = first_line.chars().take(24).collect();
                                        let id = alloc();
                                        let font_size = self.text_overlay_font_size;
                                        let color = self.text_overlay_color;
                                        let shadow = self.text_overlay_shadow;
                                        let background_box = self.text_overlay_bg_box;
                                        added_layer = Some(Layer {
                                            id,
                                            name: format!("Text: {short}"),
                                            kind: LayerKind::TextOverlay {
                                                text: text.clone(),
                                                font_size,
                                                color,
                                                shadow,
                                                background_box,
                                            },
                                            transform: LayerTransform {
                                                x: 0.04,
                                                y: 0.06,
                                                width: 0.34,
                                                height: 0.11,
                                                fit_mode: rustcast_core::LayerFitMode::Contain,
                                                ..LayerTransform::fullscreen()
                                            },
                                            vertical_transform: None,
                                            visible: true,
                                            visible_vertical: true,
                                            locked: false,
                                        });
                                        load_text_request = Some((
                                            id,
                                            text,
                                            font_size,
                                            color,
                                            shadow,
                                            background_box,
                                        ));
                                    }
                                });
                            }
                        }
                    });
            });

        self.next_id = next_id;

        if refresh_previews {
            self.monitors = list_monitors().unwrap_or_default();
            self.windows = list_windows().unwrap_or_default();
            self.spawn_thumbnail_capture(true);
        }

        if let Some(mut layer) = added_layer {
            self.add_source_submitted = true;
            let new_id = layer.id;
            if let Some((img_id, path_str)) = load_img_request
                && let (Some(state), Some(comp)) = (&self.wgpu_state, &mut self.compositor)
            {
                match comp.load_image_layer_rgba(
                    &state.device,
                    &state.queue,
                    img_id,
                    Path::new(&path_str),
                ) {
                    Ok((w, h, rgba)) => {
                        let upload = GpuOverlayUpload {
                            layer_id: img_id,
                            width: w,
                            height: h,
                            rgba,
                        };
                        self.push_overlay_to_gpu_streams(&upload);
                        self.overlay_pixel_cache.insert(img_id, upload);
                    }
                    Err(err) => {
                        self.set_capture_notice(err.to_string(), true);
                        self.close_add_source_modal(true);
                        return;
                    }
                }
            }
            if let Some((tid, txt, fsize, col, sh, bg)) = load_text_request {
                let [tw, th] = self.upload_text_layer(tid, &txt, fsize, col, sh, bg);
                // Match initial bounding box cleanly to the rendered text proportions on 16:9
                let [cw, ch] = self.landscape_res.dimensions();
                let norm_w = (tw as f32 / cw.max(1) as f32).clamp(0.10, 0.72);
                let norm_h = (th as f32 / ch.max(1) as f32).clamp(0.05, 0.45);
                layer.transform.width = norm_w;
                layer.transform.height = norm_h;
            }
            if let Some(scene) = self.scenes.get_mut(self.active_scene) {
                scene.layers.push(layer);
            }
            self.selected_layer_id = Some(new_id);
            self.image_path_draft.clear();
            self.text_overlay_draft.clear();
            self.canvas_dirty = true;
            self.sync_scene_captures();
            let _ = self.save_studio_config();
            self.close_add_source_modal(true);
        } else if close_clicked {
            self.close_add_source_modal(true);
        }
    }

}
