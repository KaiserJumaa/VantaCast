//! Anchored studio popovers: Display & Output Resolution/FPS, Precision Framing/Crop, and 1-Monitor Chat HUD.

use super::{AlertSoundSlot, RustCastApp, ViewportMode};
use crate::config::AlertSoundRouting;
use crate::icons::IconKind;
use crate::theme;
use crate::widgets::{self, StudioButtonStyle};
use eframe::egui::{self, Color32, CornerRadius, Pos2, RichText, Stroke};
use rustcast_chat::{ActivityKind, ChatBadge, ChatEmoteSpan, ChatPlatform, UnifiedChatMessage};
use rustcast_core::{CanvasTarget, LandscapeResolution, LayerFitMode, LayerKind, VerticalResolution};

impl RustCastApp {
    /// Output Resolution & FPS popover adapted from 21ar/open-ui Edits `1125356806`.
    pub(super) fn draw_output_popover(&mut self, ctx: &egui::Context) {
        let anim_t = self.output_popover_spring.value.clamp(0.0, 1.0);
        if !self.show_output_popover && anim_t <= 0.01 {
            return;
        }
        let interactive = self.show_output_popover;
        if interactive && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.show_output_popover = false;
            self.output_popover_spring.set_target(0.0, self.reduced_motion);
            return;
        }

        let vp = ctx.content_rect();
        let mut dismiss = false;
        egui::Area::new(egui::Id::unique("output_popover_scrim"))
            .order(egui::Order::Middle)
            .fixed_pos(vp.min)
            .interactable(interactive)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(vp.size(), egui::Sense::click());
                ui.painter().rect_filled(
                    rect,
                    0.0,
                    Color32::from_rgba_unmultiplied(0, 0, 0, (110.0 * anim_t) as u8),
                );
                if interactive && resp.clicked() {
                    dismiss = true;
                }
            });

        if dismiss {
            self.show_output_popover = false;
            self.output_popover_spring.set_target(0.0, self.reduced_motion);
            return;
        }

        let pop_w = 340.0f32.min(vp.width() - 24.0);
        let slide_y = if self.reduced_motion {
            0.0
        } else {
            (1.0 - anim_t) * -10.0
        };
        let pos_x = self
            .output_popover_anchor
            .x
            .clamp(vp.left() + 12.0, (vp.right() - pop_w - 12.0).max(vp.left() + 12.0));
        let pos_y = (self.output_popover_anchor.y + slide_y).max(vp.top() + 8.0);

        egui::Area::new(egui::Id::unique("output_resolution_popover"))
            .order(egui::Order::Foreground)
            .fixed_pos(Pos2::new(pos_x, pos_y))
            .interactable(interactive)
            .show(ctx, |ui| {
                ui.multiply_opacity(anim_t);
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .stroke(Stroke::new(1.0, theme::LINE))
                    .corner_radius(CornerRadius::same(10))
                    .shadow(egui::Shadow {
                        offset: [0, 10],
                        blur: 24,
                        spread: 1,
                        color: Color32::from_rgba_unmultiplied(0, 0, 0, (140.0 * anim_t) as u8),
                    })
                    .inner_margin(egui::Margin::same(14))
                    .show(ui, |ui| {
                        ui.set_width(pop_w - 28.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Display, Preview & Output")
                                    .strong()
                                    .size(13.5)
                                    .color(theme::INK),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button("Done").clicked() {
                                        self.show_output_popover = false;
                                        self.output_popover_spring
                                            .set_target(0.0, self.reduced_motion);
                                    }
                                },
                            );
                        });
                        ui.add_space(8.0);

                        // Capture Display selector + Refresh + Dual Preview toggle (cleanly housed here to keep Top Bar uncluttered)
                        ui.label(
                            RichText::new("PRIMARY DISPLAY & PREVIEW")
                                .strong()
                                .size(10.5)
                                .color(theme::MUTED),
                        );
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let current_label = self
                                .monitors
                                .get(self.selected_monitor)
                                .map(|m| m.name.as_str())
                                .unwrap_or("No Display");
                            let mut monitor_changed = false;
                            egui::ComboBox::from_id_salt("monitor_picker")
                                .width((pop_w - 112.0).max(140.0))
                                .truncate()
                                .selected_text(current_label)
                                .show_ui(ui, |ui| {
                                    for (idx, mon) in self.monitors.iter().enumerate() {
                                        if ui
                                            .selectable_value(
                                                &mut self.selected_monitor,
                                                idx,
                                                &mon.name,
                                            )
                                            .changed()
                                        {
                                            monitor_changed = true;
                                        }
                                    }
                                });
                            if monitor_changed {
                                let new_idx = self.selected_monitor;
                                if let Some(scene) = self.scenes.get_mut(self.active_scene) {
                                    for layer in &mut scene.layers {
                                        if let LayerKind::DisplayCapture { monitor_index } =
                                            &mut layer.kind
                                        {
                                            *monitor_index = new_idx;
                                            if let Some(cap) = self.active_captures.remove(&layer.id)
                                            {
                                                cap.session.stop();
                                            }
                                        }
                                    }
                                }
                                self.sync_scene_captures();
                                self.sync_gpu_direct_streams();
                            }
                            if ui.small_button("Refresh").clicked() {
                                self.refresh_devices();
                                self.toast("Refreshed displays, windows, and audio devices");
                            }
                        });
                        ui.add_space(6.0);
                        let dual_preview_on = self.viewport_mode == ViewportMode::Dual;
                        let is_dual_active = self.effective_viewport_mode() == ViewportMode::Dual;
                        if widgets::studio_button(
                            ui,
                            if is_dual_active {
                                "Dual 16:9 + 9:16 Preview: On"
                            } else {
                                "Show Dual 16:9 + 9:16 Preview"
                            },
                            Some(IconKind::Sidebar),
                            if is_dual_active {
                                StudioButtonStyle::Primary
                            } else {
                                StudioButtonStyle::Subtle
                            },
                            26.0,
                        )
                        .clicked()
                        {
                            if dual_preview_on {
                                self.set_viewport_mode(ViewportMode::LandscapeOnly);
                            } else {
                                self.set_viewport_mode(ViewportMode::Dual);
                            }
                        }
                        ui.add_space(8.0);
                        ui.separator();
                        ui.add_space(6.0);

                        let locked_out = self.is_streaming() || self.recording_session.is_some();
                        if locked_out {
                            ui.label(
                                RichText::new("Stop active Stream or Recording to change resolution.")
                                    .size(11.0)
                                    .color(theme::WARN),
                            );
                            ui.add_space(4.0);
                        }

                        ui.add_enabled_ui(!locked_out, |ui| {
                            let ldim = self.landscape_res.dimensions();
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("STREAM OUTPUT RESOLUTION")
                                        .strong()
                                        .size(10.5)
                                        .color(theme::TWITCH),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(format!("{}x{}", ldim[0], ldim[1]))
                                                .monospace()
                                                .strong()
                                                .size(11.0)
                                                .color(theme::ACCENT),
                                        );
                                    },
                                );
                            });
                            ui.add_space(4.0);
                            // Standard + 4:3 presets
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(5.0, 5.0);
                                for &(lbl, preset) in &[
                                    ("1920x1080", LandscapeResolution::P1080),
                                    ("2560x1440", LandscapeResolution::P1440),
                                    ("1664x936", LandscapeResolution::P936),
                                    ("1600x900", LandscapeResolution::P900),
                                    ("1280x720", LandscapeResolution::P720),
                                    ("1440x1080 (4:3)", LandscapeResolution::P1440x1080),
                                ] {
                                    let sel = self.landscape_res == preset;
                                    if ui.selectable_label(sel, lbl).clicked() {
                                        self.set_landscape_resolution(preset);
                                    }
                                }
                            });
                            ui.add_space(5.0);
                            // Custom W x H input so user is NEVER locked to fixed presets!
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Custom:")
                                        .size(11.0)
                                        .color(theme::MUTED),
                                );
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.custom_res_w_draft)
                                        .desired_width(54.0)
                                        .hint_text("1920"),
                                );
                                ui.label(RichText::new("x").size(11.0).color(theme::MUTED));
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.custom_res_h_draft)
                                        .desired_width(54.0)
                                        .hint_text("1080"),
                                );
                                if ui.small_button("Apply").clicked() {
                                    if let (Ok(w), Ok(h)) = (
                                        self.custom_res_w_draft.trim().parse::<u32>(),
                                        self.custom_res_h_draft.trim().parse::<u32>(),
                                    ) {
                                        self.set_landscape_resolution(
                                            LandscapeResolution::custom(w, h),
                                        );
                                    } else {
                                        self.toast("Enter valid numbers like 1920 x 1080");
                                    }
                                }
                            });
                        });

                        // Stretched-Res (e.g. 1440x1080 4:3 to 1920x1080 16:9) 1-Click Fix — always available!
                        ui.add_space(6.0);
                        let is_stretched = self.active_scene_capture_is_stretched();
                        ui.horizontal(|ui| {
                            if ui
                                .selectable_label(
                                    is_stretched,
                                    "Stretch Game to Fill 16:9 (1440x1080 to 1920x1080)",
                                )
                                .on_hover_text(
                                    "Stretches 4:3 game/monitor capture cleanly to fill 1920x1080 with zero black bars and zero top/bottom HUD cropping",
                                )
                                .clicked()
                            {
                                if is_stretched {
                                    self.set_active_scene_capture_fit(LayerFitMode::Cover);
                                    self.toast("Capture scaling set to Fill (Crop)");
                                } else {
                                    self.set_active_scene_capture_fit(LayerFitMode::Stretch);
                                    self.toast(
                                        "Capture stretched cleanly to fill stream canvas (no crop, no black bars)",
                                    );
                                }
                            }
                        });

                        ui.add_enabled_ui(!locked_out, |ui| {

                            ui.add_space(10.0);
                            let vdim = self.vertical_res.dimensions();
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("9:16 TIKTOK VERTICAL")
                                        .strong()
                                        .size(10.5)
                                        .color(theme::TIKTOK),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(format!("{}x{}", vdim[0], vdim[1]))
                                                .monospace()
                                                .size(10.5)
                                                .color(theme::MUTED),
                                        );
                                    },
                                );
                            });
                            ui.add_space(3.0);
                            if let Some(idx) = widgets::segmented_control(
                                ui,
                                "out_vres_seg",
                                None,
                                &["1080p", "720p"],
                                self.vertical_res.index(),
                                self.output_vres_spring.value,
                                30.0,
                                144.0,
                            ) {
                                self.set_vertical_resolution(VerticalResolution::from_index(idx));
                            }

                            ui.add_space(10.0);
                            ui.label(
                                RichText::new("FRAME RATE")
                                    .strong()
                                    .size(10.5)
                                    .color(theme::MUTED),
                            );
                            ui.add_space(3.0);
                            if let Some(idx) = widgets::segmented_control(
                                ui,
                                "out_fps_seg",
                                None,
                                &["30 FPS", "60 FPS"],
                                if self.output_fps == 60 { 1 } else { 0 },
                                self.output_fps_spring.value,
                                30.0,
                                144.0,
                            ) {
                                self.set_output_fps(if idx == 1 { 60 } else { 30 });
                            }

                            ui.add_space(10.0);
                            ui.separator();
                            ui.add_space(8.0);
                            let est_mb = (self.stream_delay_secs as f32
                                * (self.stream_bitrate_kbps as f32 / 8.0))
                                / 1024.0;
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("STREAM DELAY (ANTI-SNIPE)")
                                        .strong()
                                        .size(10.5)
                                        .color(theme::MUTED),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let badge = if self.stream_delay_secs == 0 {
                                            "Off · Live".to_owned()
                                        } else {
                                            format!(
                                                "{}s · ~{:.0} MB RAM",
                                                self.stream_delay_secs,
                                                est_mb.max(1.0)
                                            )
                                        };
                                        ui.label(
                                            RichText::new(badge).monospace().size(10.5).color(
                                                if self.stream_delay_secs > 0 {
                                                    theme::ACCENT
                                                } else {
                                                    theme::MUTED
                                                },
                                            ),
                                        );
                                    },
                                );
                            });
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                for &(lbl, secs) in
                                    &[("Off", 0u32), ("15s", 15), ("30s", 30), ("60s", 60)]
                                {
                                    let sel = self.stream_delay_secs == secs;
                                    if ui.selectable_label(sel, lbl).clicked() {
                                        self.stream_delay_secs = secs;
                                        let _ = self.save_studio_config();
                                    }
                                }
                            });
                            ui.add_space(4.0);
                            let mut d_f = self.stream_delay_secs as f32;
                            let d_txt = if self.stream_delay_secs == 0 {
                                "Off".to_owned()
                            } else {
                                format!("{}s", self.stream_delay_secs)
                            };
                            if widgets::ruler_slider(
                                ui,
                                "Custom Delay",
                                &mut d_f,
                                0.0..=300.0,
                                0.0,
                                &d_txt,
                                theme::ACCENT,
                            ) {
                                self.stream_delay_secs = d_f.round() as u32;
                                let _ = self.save_studio_config();
                            }
                            ui.label(
                                RichText::new(
                                    "Queues compressed video in RAM — 0 ms game input lag.",
                                )
                                .size(10.0)
                                .color(theme::MUTED),
                            );
                            ui.add_space(6.0);
                            if ui
                                .checkbox(
                                    &mut self.auto_gaming_mode,
                                    "Auto-Pause UI Preview when Game is Focused (Max FPS)",
                                )
                                .changed()
                            {
                                let _ = self.save_studio_config();
                            }
                        });
                    });
            });
    }

    /// Precision Framing, Zoom, Pan & Crop sheet adapted from 21ar/open-ui Edits `1902100962`.
    /// Lets the user customize *exactly* what region of a source is shown on Twitch 16:9 vs TikTok 9:16.
    pub(super) fn draw_framing_popover(&mut self, ctx: &egui::Context) {
        let anim_t = self.framing_popover_spring.value.clamp(0.0, 1.0);
        if !self.show_framing_popover && anim_t <= 0.01 {
            return;
        }
        let interactive = self.show_framing_popover;
        if interactive && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.show_framing_popover = false;
            self.framing_popover_spring.set_target(0.0, self.reduced_motion);
            return;
        }

        let vp = ctx.content_rect();
        let mut dismiss = false;
        egui::Area::new(egui::Id::unique("framing_popover_scrim"))
            .order(egui::Order::Middle)
            .fixed_pos(vp.min)
            .interactable(interactive)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(vp.size(), egui::Sense::click());
                ui.painter().rect_filled(
                    rect,
                    0.0,
                    Color32::from_rgba_unmultiplied(0, 0, 0, (90.0 * anim_t) as u8),
                );
                if interactive && resp.clicked() {
                    dismiss = true;
                }
            });

        if dismiss {
            self.show_framing_popover = false;
            self.framing_popover_spring.set_target(0.0, self.reduced_motion);
            return;
        }

        let Some(sel_id) = self.selected_layer_id else {
            self.show_framing_popover = false;
            self.framing_popover_spring.set_target(0.0, self.reduced_motion);
            return;
        };

        let pop_w = 360.0f32.min(vp.width() - 24.0);
        let slide_y = if self.reduced_motion {
            0.0
        } else {
            (1.0 - anim_t) * -10.0
        };
        let pos_x = self
            .framing_popover_anchor
            .x
            .clamp(vp.left() + 12.0, (vp.right() - pop_w - 12.0).max(vp.left() + 12.0));
        let pos_y = (self.framing_popover_anchor.y + slide_y)
            .clamp(vp.top() + 12.0, (vp.bottom() - 420.0).max(vp.top() + 12.0));

        let active_target = self.active_canvas;
        let accent = match active_target {
            CanvasTarget::Landscape => theme::ACCENT,
            CanvasTarget::Vertical => theme::TIKTOK,
        };

        egui::Area::new(egui::Id::unique("layer_framing_popover"))
            .order(egui::Order::Foreground)
            .fixed_pos(Pos2::new(pos_x, pos_y))
            .interactable(interactive)
            .show(ctx, |ui| {
                ui.multiply_opacity(anim_t);
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .stroke(Stroke::new(1.0, accent))
                    .corner_radius(CornerRadius::same(10))
                    .shadow(egui::Shadow {
                        offset: [0, 12],
                        blur: 28,
                        spread: 2,
                        color: Color32::from_rgba_unmultiplied(0, 0, 0, (150.0 * anim_t) as u8),
                    })
                    .inner_margin(egui::Margin::same(14))
                    .show(ui, |ui| {
                        ui.set_width(pop_w - 28.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "Frame & Crop · {}",
                                    active_target.label()
                                ))
                                .strong()
                                .size(13.5)
                                .color(theme::INK),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button("Done").clicked() {
                                        self.show_framing_popover = false;
                                        self.framing_popover_spring
                                            .set_target(0.0, self.reduced_motion);
                                    }
                                },
                            );
                        });
                        ui.add_space(4.0);

                        // Quick target switcher right inside the framing sheet
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Screen:").size(11.5).color(theme::MUTED));
                            if widgets::filter_pill(
                                ui,
                                "Twitch 16:9",
                                self.active_canvas == CanvasTarget::Landscape,
                                theme::TWITCH,
                            )
                            .clicked()
                            {
                                self.active_canvas = CanvasTarget::Landscape;
                            }
                            if widgets::filter_pill(
                                ui,
                                "TikTok 9:16",
                                self.active_canvas == CanvasTarget::Vertical,
                                theme::TIKTOK,
                            )
                            .clicked()
                            {
                                self.active_canvas = CanvasTarget::Vertical;
                            }
                        });
                        ui.add_space(8.0);

                        if let Some(scene) = self.scenes.get_mut(self.active_scene)
                            && let Some(layer) =
                                scene.layers.iter_mut().find(|l| l.id == sel_id)
                        {
                            let cur_target = self.active_canvas;
                            let fit_idx = layer.transform_for(cur_target).fit_mode.index();
                            if (self.framing_fit_spring.target - fit_idx as f32).abs() > 0.01 {
                                self.framing_fit_spring
                                    .set_target(fit_idx as f32, self.reduced_motion);
                            }

                            ui.label(
                                RichText::new("ASPECT FRAMING MODE")
                                    .strong()
                                    .size(10.5)
                                    .color(theme::MUTED),
                            );
                            ui.add_space(3.0);
                            if let Some(chosen) = widgets::segmented_control(
                                ui,
                                "framing_fit_seg",
                                None,
                                &["Fill (Crop)", "Fit (Full)", "Stretch"],
                                fit_idx,
                                self.framing_fit_spring.value,
                                30.0,
                                102.0,
                            ) {
                                layer.transform_mut_for(cur_target).fit_mode =
                                    LayerFitMode::from_index(chosen);
                                self.framing_fit_spring
                                    .set_target(chosen as f32, self.reduced_motion);
                                self.canvas_dirty = true;
                            }

                            ui.add_space(8.0);
                            let mut changed = false;
                            let t = layer.transform_mut_for(cur_target);

                            let zoom_txt = format!("{:.2}x", t.zoom);
                            changed |= widgets::ruler_slider(
                                ui,
                                "Zoom (double-click to reset)",
                                &mut t.zoom,
                                1.0..=3.0,
                                1.0,
                                &zoom_txt,
                                accent,
                            );
                            ui.add_space(4.0);

                            let pan_x_txt = format!("{:.0}%", t.pan_x * 100.0);
                            changed |= widgets::ruler_slider(
                                ui,
                                "Horizontal Focus (Pan X)",
                                &mut t.pan_x,
                                0.0..=1.0,
                                0.5,
                                &pan_x_txt,
                                accent,
                            );
                            ui.add_space(4.0);

                            let pan_y_txt = format!("{:.0}%", t.pan_y * 100.0);
                            changed |= widgets::ruler_slider(
                                ui,
                                "Vertical Focus (Pan Y)",
                                &mut t.pan_y,
                                0.0..=1.0,
                                0.5,
                                &pan_y_txt,
                                accent,
                            );
                            ui.add_space(6.0);
                            ui.separator();
                            ui.add_space(4.0);

                            let cl_txt = format!("{:.0}%", t.crop_left * 100.0);
                            changed |= widgets::ruler_slider(
                                ui,
                                "Crop Left",
                                &mut t.crop_left,
                                0.0..=0.45,
                                0.0,
                                &cl_txt,
                                theme::ACCENT,
                            );
                            let cr_txt = format!("{:.0}%", t.crop_right * 100.0);
                            changed |= widgets::ruler_slider(
                                ui,
                                "Crop Right",
                                &mut t.crop_right,
                                0.0..=0.45,
                                0.0,
                                &cr_txt,
                                theme::ACCENT,
                            );
                            let ct_txt = format!("{:.0}%", t.crop_top * 100.0);
                            changed |= widgets::ruler_slider(
                                ui,
                                "Crop Top",
                                &mut t.crop_top,
                                0.0..=0.45,
                                0.0,
                                &ct_txt,
                                theme::ACCENT,
                            );
                            let cb_txt = format!("{:.0}%", t.crop_bottom * 100.0);
                            changed |= widgets::ruler_slider(
                                ui,
                                "Crop Bottom",
                                &mut t.crop_bottom,
                                0.0..=0.45,
                                0.0,
                                &cb_txt,
                                theme::ACCENT,
                            );

                            if changed {
                                t.clamp_valid();
                                self.canvas_dirty = true;
                            }

                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                let vis = layer.visible_mut_for(cur_target);
                                if ui
                                    .checkbox(
                                        vis,
                                        format!("Show on {}", cur_target.short_label()),
                                    )
                                    .changed()
                                {
                                    self.canvas_dirty = true;
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.button("Reset Framing").clicked() {
                                            layer.transform_mut_for(cur_target).reset_framing();
                                            self.framing_fit_spring
                                                .set_target(0.0, self.reduced_motion);
                                            self.canvas_dirty = true;
                                        }
                                    },
                                );
                            });
                        }
                    });
            });
    }

    /// Compact anchored popover for configuring the 1-monitor transparent click-through In-Game Chat HUD.
    pub(super) fn draw_hud_popover(&mut self, ctx: &egui::Context) {
        let anim_t = self.hud_popover_spring.value.clamp(0.0, 1.0);
        if !self.show_hud_popover && anim_t <= 0.01 {
            return;
        }
        let interactive = self.show_hud_popover;
        if interactive && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.show_hud_popover = false;
            self.hud_popover_spring.set_target(0.0, self.reduced_motion);
            return;
        }

        let vp = ctx.content_rect();
        let mut dismiss = false;
        egui::Area::new(egui::Id::unique("chat_hud_popover_scrim"))
            .order(egui::Order::Middle)
            .fixed_pos(vp.min)
            .interactable(interactive)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(vp.size(), egui::Sense::click());
                ui.painter().rect_filled(
                    rect,
                    0.0,
                    Color32::from_rgba_unmultiplied(0, 0, 0, (110.0 * anim_t) as u8),
                );
                if interactive && resp.clicked() {
                    dismiss = true;
                }
            });
        if dismiss {
            self.show_hud_popover = false;
            self.hud_popover_spring.set_target(0.0, self.reduced_motion);
            return;
        }

        let pop_w = 340.0f32.min(vp.width() - 24.0);
        let slide_y = if self.reduced_motion {
            0.0
        } else {
            (1.0 - anim_t) * -10.0
        };
        let pos_x = self
            .hud_popover_anchor
            .x
            .clamp(vp.left() + 12.0, (vp.right() - pop_w - 12.0).max(vp.left() + 12.0));
        let pos_y = (self.hud_popover_anchor.y + slide_y).max(vp.top() + 8.0);

        let mut push_test_msg = false;
        egui::Area::new(egui::Id::unique("chat_hud_popover"))
            .order(egui::Order::Foreground)
            .fixed_pos(Pos2::new(pos_x, pos_y))
            .interactable(interactive)
            .show(ctx, |ui| {
                ui.multiply_opacity(anim_t);
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .stroke(Stroke::new(
                        1.0,
                        if self.chat_hud_cfg.enabled {
                            theme::OK
                        } else {
                            theme::ACCENT
                        },
                    ))
                    .corner_radius(CornerRadius::same(10))
                    .shadow(egui::Shadow {
                        offset: [0, 12],
                        blur: 28,
                        spread: 2,
                        color: Color32::from_rgba_unmultiplied(0, 0, 0, (150.0 * anim_t) as u8),
                    })
                    .inner_margin(egui::Margin::same(14))
                    .show(ui, |ui| {
                        let inner_w = pop_w - 28.0;
                        ui.set_width(inner_w);

                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("1-Monitor Transparent Chat HUD")
                                    .strong()
                                    .size(13.5)
                                    .color(theme::INK),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button("Done").clicked() {
                                        self.show_hud_popover = false;
                                        self.hud_popover_spring
                                            .set_target(0.0, self.reduced_motion);
                                    }
                                },
                            );
                        });
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "Pure floating chat with platform icons and zero background box. Unlock to drag anywhere on screen and drag any corner or edge to resize.",
                                )
                                .size(11.0)
                                .color(theme::MUTED),
                            )
                            .wrap(),
                        );
                        ui.add_space(4.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "Latency note: On 1 monitor, topmost floating overlays can force DWM composition and add input delay in competitive FPS games (especially if Windows MPO is disabled). Turn Chat HUD off for zero-delay matches.",
                                )
                                .size(10.5)
                                .color(theme::WARN),
                            )
                            .wrap(),
                        );
                        ui.add_space(8.0);

                        let mut cfg_dirty = false;
                        if widgets::studio_button(
                            ui,
                            if self.chat_hud_cfg.enabled {
                                "Turn Off Chat HUD"
                            } else {
                                "Enable Floating Chat HUD"
                            },
                            Some(IconKind::Eye),
                            if self.chat_hud_cfg.enabled {
                                StudioButtonStyle::Danger
                            } else {
                                StudioButtonStyle::Primary
                            },
                            30.0,
                        )
                        .clicked()
                        {
                            self.chat_hud_cfg.enabled = !self.chat_hud_cfg.enabled;
                            cfg_dirty = true;
                        }

                        ui.add_space(6.0);
                        if widgets::studio_button(
                            ui,
                            if self.chat_hud_cfg.click_through {
                                "Unlock: Free-Roam Move & Resize"
                            } else {
                                "Lock HUD (Click-Through, No Background)"
                            },
                            Some(if self.chat_hud_cfg.click_through {
                                IconKind::Unlock
                            } else {
                                IconKind::Lock
                            }),
                            if self.chat_hud_cfg.click_through {
                                StudioButtonStyle::Subtle
                            } else {
                                StudioButtonStyle::ActiveWarn
                            },
                            30.0,
                        )
                        .clicked()
                        {
                            self.chat_hud_cfg.enabled = true;
                            self.chat_hud_cfg.click_through = !self.chat_hud_cfg.click_through;
                            cfg_dirty = true;
                        }

                        if !self.chat_hud_cfg.click_through {
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(
                                    "Placement active: drag the cyan frame anywhere on your screen or pull any corner/edge to resize.",
                                )
                                .size(10.5)
                                .color(theme::ACCENT),
                            );
                        }

                        ui.add_space(8.0);
                        let op_txt = format!("{:.0}%", self.chat_hud_cfg.opacity * 100.0);
                        if widgets::ruler_slider(
                            ui,
                            "Text Opacity",
                            &mut self.chat_hud_cfg.opacity,
                            0.20..=1.0,
                            0.92,
                            &op_txt,
                            theme::ACCENT,
                        ) {
                            cfg_dirty = true;
                        }
                        ui.add_space(4.0);

                        let mut w_f = self.chat_hud_cfg.width as f32;
                        let w_txt = format!("{} px", self.chat_hud_cfg.width);
                        if widgets::ruler_slider(
                            ui,
                            "Chat Width",
                            &mut w_f,
                            180.0..=900.0,
                            380.0,
                            &w_txt,
                            theme::ACCENT,
                        ) {
                            self.chat_hud_cfg.width = w_f.round() as i32;
                            cfg_dirty = true;
                        }
                        ui.add_space(4.0);

                        let mut h_f = self.chat_hud_cfg.height as f32;
                        let h_txt = format!("{} px", self.chat_hud_cfg.height);
                        if widgets::ruler_slider(
                            ui,
                            "Chat Height",
                            &mut h_f,
                            100.0..=800.0,
                            300.0,
                            &h_txt,
                            theme::ACCENT,
                        ) {
                            self.chat_hud_cfg.height = h_f.round() as i32;
                            cfg_dirty = true;
                        }
                        ui.add_space(4.0);

                        let mut f_f = self.chat_hud_cfg.font_size as f32;
                        let f_txt = format!("{} px", self.chat_hud_cfg.font_size);
                        if widgets::ruler_slider(
                            ui,
                            "Text & Icon Size",
                            &mut f_f,
                            11.0..=30.0,
                            16.0,
                            &f_txt,
                            theme::ACCENT,
                        ) {
                            self.chat_hud_cfg.font_size = f_f.round() as i32;
                            cfg_dirty = true;
                        }

                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("AUTO-HIDE OLD CHATS")
                                    .strong()
                                    .size(10.5)
                                    .color(theme::MUTED),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    for &(lbl, secs) in &[
                                        ("Never", 0u32),
                                        ("2m", 120),
                                        ("1m", 60),
                                        ("30s", 30),
                                    ] {
                                        if widgets::filter_pill(
                                            ui,
                                            lbl,
                                            self.chat_hud_cfg.auto_hide_secs == secs,
                                            theme::ACCENT,
                                        )
                                        .clicked()
                                        {
                                            self.chat_hud_cfg.auto_hide_secs = secs;
                                            cfg_dirty = true;
                                        }
                                    }
                                },
                            );
                        });

                        ui.add_space(8.0);
                        if ui
                            .checkbox(
                                &mut self.chat_hud_cfg.show_emotes,
                                "Show Chat Emote Pictures (Twitch & 7TV, cached static sprites, 0% GPU)",
                            )
                            .changed()
                        {
                            cfg_dirty = true;
                        }
                        if ui
                            .checkbox(
                                &mut self.chat_hud_cfg.hide_from_capture,
                                "Hide HUD from Stream Capture (only visible to you)",
                            )
                            .changed()
                        {
                            cfg_dirty = true;
                        }
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui.button("Preview Chat & Emotes").clicked() {
                                push_test_msg = true;
                            }
                            if ui.button("Reset Position").clicked() {
                                self.chat_hud_cfg.pos_x = None;
                                self.chat_hud_cfg.pos_y = None;
                                self.chat_hud_cfg.width = 380;
                                self.chat_hud_cfg.height = 300;
                                cfg_dirty = true;
                            }
                        });
                        if cfg_dirty {
                            let _ = self.save_studio_config();
                        }
                    });
            });

        if push_test_msg {
            self.chat_hud_cfg.enabled = true;
            let lul_url = "https://static-cdn.jtvnw.net/emoticons/v2/425618/static/dark/2.0";
            let samples = [
                (
                    ChatPlatform::Twitch,
                    "helmutt__",
                    [239, 83, 80],
                    "LUL LUL LUL clean shot!",
                    vec![
                        ChatEmoteSpan {
                            start_char: 0,
                            end_char: 2,
                            url: lul_url.to_owned(),
                        },
                        ChatEmoteSpan {
                            start_char: 4,
                            end_char: 6,
                            url: lul_url.to_owned(),
                        },
                        ChatEmoteSpan {
                            start_char: 8,
                            end_char: 10,
                            url: lul_url.to_owned(),
                        },
                    ],
                ),
                (
                    ChatPlatform::TikTok,
                    "tok_live",
                    [37, 244, 238],
                    "TikTok chat floating right over gameplay!",
                    Vec::new(),
                ),
                (
                    ChatPlatform::YouTube,
                    "YT_Fan",
                    [255, 110, 110],
                    "YouTube live message coming through clean.",
                    Vec::new(),
                ),
                (
                    ChatPlatform::Kick,
                    "KickClutch",
                    [83, 252, 24],
                    "Kick chat unified right alongside everyone else!",
                    Vec::new(),
                ),
            ];
            for (platform, author, rgb_col, body, emotes) in samples {
                self.push_chat_message(UnifiedChatMessage {
                    platform,
                    author: author.to_owned(),
                    author_rgb: rgb_col,
                    badges: vec![ChatBadge::Subscriber],
                    body: body.to_owned(),
                    emotes,
                });
            }
        }
    }

    /// Zero-GPU native Alert Sound Effects popover: built-in chime + optional custom `.wav`/`.mp3`
    /// default sound and per-event overrides (Follows, Subs, Gifts/Donations).
    pub(super) fn draw_alert_sound_popover(&mut self, ctx: &egui::Context) {
        if !self.show_alert_sound_popover {
            return;
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.show_alert_sound_popover = false;
            return;
        }

        let vp = ctx.content_rect();
        let mut dismiss = false;
        egui::Area::new(egui::Id::unique("alert_sound_popover_scrim"))
            .order(egui::Order::Middle)
            .fixed_pos(vp.min)
            .interactable(true)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(vp.size(), egui::Sense::click());
                ui.painter()
                    .rect_filled(rect, 0.0, Color32::from_rgba_unmultiplied(0, 0, 0, 95));
                if resp.clicked() {
                    dismiss = true;
                }
            });
        if dismiss {
            self.show_alert_sound_popover = false;
            return;
        }

        let pop_w = 370.0f32.min(vp.width() - 24.0);
        let pos_x = self
            .alert_sound_popover_anchor
            .x
            .clamp(vp.left() + 12.0, (vp.right() - pop_w - 12.0).max(vp.left() + 12.0));
        let pos_y = self
            .alert_sound_popover_anchor
            .y
            .clamp(vp.top() + 44.0, (vp.bottom() - 360.0).max(vp.top() + 44.0));

        let mut cfg_dirty = false;
        let mut pick_slot: Option<AlertSoundSlot> = None;
        let mut preview_kind: Option<ActivityKind> = None;

        egui::Area::new(egui::Id::unique("alert_sound_popover_card"))
            .order(egui::Order::Foreground)
            .fixed_pos(Pos2::new(pos_x, pos_y))
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .stroke(Stroke::new(1.0, theme::LINE))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(egui::Margin::same(14))
                    .show(ui, |ui| {
                        ui.set_width(pop_w - 28.0);

                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Alert Sound Effects")
                                    .strong()
                                    .size(13.5)
                                    .color(theme::INK),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button("Close").clicked() {
                                        self.show_alert_sound_popover = false;
                                    }
                                },
                            );
                        });
                        ui.label(
                            RichText::new(
                                "Native zero-GPU alert audio (.wav, .mp3, .m4a, .flac). Uses the built-in chime unless you pick a custom sound.",
                            )
                            .size(11.0)
                            .color(theme::MUTED),
                        );
                        ui.add_space(8.0);

                        // Master Enable + Volume
                        ui.horizontal(|ui| {
                            if ui
                                .checkbox(&mut self.alert_sound_cfg.enabled, "Enable Alert Sounds")
                                .changed()
                            {
                                cfg_dirty = true;
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        RichText::new(format!(
                                            "{}%",
                                            (self.alert_sound_cfg.volume * 100.0).round() as u32
                                        ))
                                        .monospace()
                                        .size(11.0)
                                        .color(theme::INK),
                                    );
                                    if ui
                                        .add(
                                            egui::Slider::new(
                                                &mut self.alert_sound_cfg.volume,
                                                0.0..=1.0,
                                            )
                                            .show_value(false),
                                        )
                                        .changed()
                                    {
                                        cfg_dirty = true;
                                    }
                                    ui.label(RichText::new("Vol").size(11.0).color(theme::MUTED));
                                },
                            );
                        });
                        ui.add_space(6.0);

                        // Audio Routing (Stream Only keeps Valorant footsteps 100% clean!)
                        ui.label(
                            RichText::new("AUDIO OUTPUT ROUTE")
                                .strong()
                                .size(10.5)
                                .color(theme::MUTED),
                        );
                        ui.add_space(3.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                            for &(label, route, tip) in &[
                                (
                                    "Headphones + Stream",
                                    AlertSoundRouting::HeadphonesAndStream,
                                    "Hear alerts on your headphones and mix directly into stream audio",
                                ),
                                (
                                    "Stream Only",
                                    AlertSoundRouting::StreamOnly,
                                    "Viewers hear alert sounds while your in-game footsteps stay undisturbed",
                                ),
                                (
                                    "Headphones Only",
                                    AlertSoundRouting::HeadphonesOnly,
                                    "Plays on your headphones only (Desktop Audio loopback carries it to stream with zero echo)",
                                ),
                            ] {
                                if widgets::filter_pill(
                                    ui,
                                    label,
                                    self.alert_sound_cfg.routing == route,
                                    theme::ACCENT,
                                )
                                .on_hover_text(tip)
                                .clicked()
                                {
                                    self.alert_sound_cfg.routing = route;
                                    cfg_dirty = true;
                                }
                            }
                        });

                        ui.add_space(8.0);
                        ui.separator();
                        ui.add_space(6.0);

                        // Helper to render one sound slot row
                        let mut draw_slot = |ui: &mut egui::Ui,
                                             title: &str,
                                             empty_lbl: &str,
                                             slot: AlertSoundSlot,
                                             kind: ActivityKind,
                                             path_val: &mut String| {
                            let file_label = if path_val.trim().is_empty() {
                                empty_lbl.to_owned()
                            } else {
                                std::path::Path::new(path_val.trim())
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or(path_val.trim())
                                    .to_owned()
                            };
                            let has_custom = !path_val.trim().is_empty();
                            egui::Frame::new()
                                .fill(theme::ELEVATED)
                                .stroke(Stroke::new(1.0, theme::LINE))
                                .corner_radius(CornerRadius::same(6))
                                .inner_margin(egui::Margin::symmetric(8, 6))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.vertical(|ui| {
                                            ui.label(
                                                RichText::new(title)
                                                    .strong()
                                                    .size(11.5)
                                                    .color(theme::INK),
                                            );
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(file_label)
                                                        .size(10.5)
                                                        .color(if has_custom {
                                                            theme::OK
                                                        } else {
                                                            theme::MUTED
                                                        }),
                                                )
                                                .truncate(),
                                            );
                                        });
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                ui.spacing_mut().item_spacing.x = 4.0;
                                                if has_custom && ui.small_button("Reset").clicked() {
                                                    path_val.clear();
                                                    cfg_dirty = true;
                                                }
                                                if ui.small_button("Play").clicked() {
                                                    preview_kind = Some(kind);
                                                }
                                                if ui.small_button("Browse").clicked() {
                                                    pick_slot = Some(slot);
                                                }
                                            },
                                        );
                                    });
                                });
                            ui.add_space(4.0);
                        };

                        let mut def_path = self.alert_sound_cfg.default_sound_path.clone();
                        let mut fol_path = self.alert_sound_cfg.follow_sound_path.clone();
                        let mut sub_path = self.alert_sound_cfg.sub_sound_path.clone();
                        let mut gift_path = self.alert_sound_cfg.gift_donation_sound_path.clone();

                        draw_slot(
                            ui,
                            "Default Alert Sound (All Events)",
                            "Built-in VantaCast Chime",
                            AlertSoundSlot::Default,
                            ActivityKind::Follow,
                            &mut def_path,
                        );
                        ui.label(
                            RichText::new("OPTIONAL PER-EVENT OVERRIDES")
                                .strong()
                                .size(10.0)
                                .color(theme::MUTED),
                        );
                        ui.add_space(3.0);
                        draw_slot(
                            ui,
                            "Follows & Raids",
                            "Using Default",
                            AlertSoundSlot::Follow,
                            ActivityKind::Follow,
                            &mut fol_path,
                        );
                        draw_slot(
                            ui,
                            "Subs & Gift Subs",
                            "Using Default",
                            AlertSoundSlot::Sub,
                            ActivityKind::Sub,
                            &mut sub_path,
                        );
                        draw_slot(
                            ui,
                            "Gifts, Bits & Donations",
                            "Using Default",
                            AlertSoundSlot::GiftDonation,
                            ActivityKind::Bits,
                            &mut gift_path,
                        );

                        if def_path != self.alert_sound_cfg.default_sound_path {
                            self.alert_sound_cfg.default_sound_path = def_path;
                        }
                        if fol_path != self.alert_sound_cfg.follow_sound_path {
                            self.alert_sound_cfg.follow_sound_path = fol_path;
                        }
                        if sub_path != self.alert_sound_cfg.sub_sound_path {
                            self.alert_sound_cfg.sub_sound_path = sub_path;
                        }
                        if gift_path != self.alert_sound_cfg.gift_donation_sound_path {
                            self.alert_sound_cfg.gift_donation_sound_path = gift_path;
                        }
                    });
            });

        if cfg_dirty {
            let _ = self.save_studio_config();
        }
        if let Some(slot) = pick_slot {
            self.open_alert_sound_picker(slot);
        }
        if let Some(kind) = preview_kind {
            self.play_alert_sound_for(kind, true);
        }
    }
}
