//! Multi-Source Privacy Shield modal styled cleanly like Add Source.
//!
//! Lets the streamer choose 1, 2, or N allowed games/windows (with live window preview cards);
//! every excluded window (Chrome tabs, Discord DMs, File Explorer, desktop) is automatically
//! hidden behind the zero-latency obsidian Privacy Shield VRAM card when streaming Primary Display.

use super::{RustCastApp, ThumbKey};
use crate::icons::{self, IconKind};
use crate::{theme, widgets};
use eframe::egui::{self, Color32, CornerRadius, Pos2, RichText, Stroke};
use rustcast_capture::list_windows;

impl RustCastApp {
    pub(super) fn draw_privacy_popover(&mut self, ctx: &egui::Context) {
        if !self.show_privacy_popover {
            return;
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.show_privacy_popover = false;
            return;
        }

        let vp = ctx.content_rect();
        let mut dismiss = false;
        egui::Area::new(egui::Id::unique("privacy_modal_scrim"))
            .order(egui::Order::Middle)
            .fixed_pos(vp.min)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(vp.size(), egui::Sense::click());
                ui.painter().rect_filled(
                    rect,
                    0.0,
                    Color32::from_rgba_unmultiplied(0, 0, 0, 145),
                );
                if resp.clicked() {
                    dismiss = true;
                }
            });
        if dismiss {
            self.show_privacy_popover = false;
            return;
        }

        let modal_w = (vp.width() * 0.62).clamp(480.0, 680.0).min(vp.width() - 24.0);
        let modal_h = (vp.height() * 0.72).clamp(400.0, 580.0).min(vp.height() - 28.0);
        let modal_pos = Pos2::new(
            vp.center().x - modal_w * 0.5,
            vp.center().y - modal_h * 0.5,
        );

        let mut changed = false;
        let mut refresh_now = false;

        egui::Area::new(egui::Id::unique("privacy_shield_modal"))
            .order(egui::Order::Foreground)
            .fixed_pos(modal_pos)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .stroke(Stroke::new(1.0, theme::LINE_STRONG))
                    .corner_radius(CornerRadius::same(12))
                    .shadow(egui::Shadow {
                        offset: [0, 16],
                        blur: 36,
                        spread: 2,
                        color: Color32::from_rgba_unmultiplied(0, 0, 0, 175),
                    })
                    .inner_margin(egui::Margin::same(16))
                    .show(ui, |ui| {
                        let inner_w = (modal_w - 32.0).max(260.0);
                        let inner_h = (modal_h - 32.0).max(240.0);
                        ui.set_min_size(egui::vec2(inner_w, inner_h));
                        ui.set_max_size(egui::vec2(inner_w, inner_h));

                        // Header
                        ui.horizontal(|ui| {
                            icons::draw(ui, IconKind::Lock, 16.0, theme::INK);
                            ui.label(
                                RichText::new("Privacy Shield — Allowed Sources")
                                    .strong()
                                    .size(15.0)
                                    .color(theme::INK),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.button("Close").clicked() {
                                        self.show_privacy_popover = false;
                                    }
                                    if ui.button("Refresh Windows").clicked() {
                                        refresh_now = true;
                                    }
                                },
                            );
                        });
                        ui.add_space(4.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "Pick the games or apps allowed to appear on Primary Display. Every other window is excluded and instantly replaced with the dark Privacy Shield on stream.",
                                )
                                .size(11.5)
                                .color(theme::MUTED),
                            )
                            .wrap(),
                        );
                        ui.add_space(8.0);

                        // Master Enable / Disable toggle
                        if widgets::studio_button(
                            ui,
                            if self.privacy_shield.enabled {
                                "Privacy Shield Active — Only Listed Sources Show on Stream"
                            } else {
                                "Enable Privacy Shield (Hide Excluded Windows)"
                            },
                            Some(IconKind::Lock),
                            if self.privacy_shield.enabled {
                                widgets::StudioButtonStyle::Primary
                            } else {
                                widgets::StudioButtonStyle::Subtle
                            },
                            32.0,
                        )
                        .clicked()
                        {
                            self.privacy_shield.enabled = !self.privacy_shield.enabled;
                            changed = true;
                        }

                        ui.add_space(10.0);

                        // Custom Privacy Screen visual (built-in shield OR custom PNG/JPG/WEBP/BMP/GIF — 0% in-game cost!)
                        let mut pick_media = false;
                        let mut clear_media = false;
                        egui::Frame::new()
                            .fill(theme::ELEVATED)
                            .stroke(Stroke::new(1.0, theme::LINE))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(egui::Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                                ui.set_width((inner_w - 20.0).max(200.0));
                                ui.horizontal(|ui| {
                                    if let Some(tex) = &self.privacy_media_preview_tex {
                                        ui.add(
                                            egui::Image::new((tex.id(), egui::vec2(56.0, 32.0)))
                                                .corner_radius(CornerRadius::same(4)),
                                        );
                                    }
                                    ui.vertical(|ui| {
                                        ui.label(
                                            RichText::new("PRIVACY SCREEN VISUAL (0% IN-GAME COST)")
                                                .strong()
                                                .size(10.5)
                                                .color(theme::MUTED),
                                        );
                                        let custom_set =
                                            !self.privacy_shield.media_path.trim().is_empty();
                                        let media_lbl = if !custom_set {
                                            "Built-in Obsidian Shield".to_owned()
                                        } else {
                                            let fname = std::path::Path::new(
                                                self.privacy_shield.media_path.trim(),
                                            )
                                            .file_name()
                                            .and_then(|s| s.to_str())
                                            .unwrap_or("Custom media");
                                            if self.privacy_media_frames.len() > 1 {
                                                format!(
                                                    "{fname} ({}-frame GIF)",
                                                    self.privacy_media_frames.len()
                                                )
                                            } else {
                                                fname.to_owned()
                                            }
                                        };
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(media_lbl)
                                                    .strong()
                                                    .size(11.5)
                                                    .color(if custom_set {
                                                        theme::OK
                                                    } else {
                                                        theme::INK
                                                    }),
                                            )
                                            .truncate(),
                                        );
                                    });
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0;
                                            if !self.privacy_shield.media_path.trim().is_empty()
                                                && ui.button("Reset").clicked()
                                            {
                                                clear_media = true;
                                            }
                                            let picking = self.privacy_media_picker_rx.is_some();
                                            if ui
                                                .add_enabled(
                                                    !picking,
                                                    egui::Button::new(if picking {
                                                        "Waiting..."
                                                    } else {
                                                        "Choose Image / GIF"
                                                    }),
                                                )
                                                .on_hover_text(
                                                    "Pick a PNG, JPG, WEBP, BMP, or animated GIF (cached in VRAM, 0% FPS hit while in-game)",
                                                )
                                                .clicked()
                                            {
                                                pick_media = true;
                                            }
                                        },
                                    );
                                });
                            });
                        if pick_media {
                            self.open_privacy_media_picker();
                        }
                        if clear_media {
                            self.clear_privacy_media();
                        }

                        ui.add_space(10.0);

                        // Section 1: Currently Allowed Sources (chips/rows with Remove button)
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "ALLOWED ON STREAM ({} {})",
                                    self.privacy_shield.allowed_sources.len(),
                                    if self.privacy_shield.allowed_sources.len() == 1 {
                                        "SOURCE"
                                    } else {
                                        "SOURCES"
                                    }
                                ))
                                .strong()
                                .size(11.0)
                                .color(theme::OK),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        RichText::new("All other windows excluded")
                                            .size(10.5)
                                            .color(theme::MUTED),
                                    );
                                },
                            );
                        });
                        ui.add_space(4.0);

                        let mut remove_idx: Option<usize> = None;
                        egui::Frame::new()
                            .fill(theme::BG_DEEP)
                            .stroke(Stroke::new(1.0, theme::LINE))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(egui::Margin::same(8))
                            .show(ui, |ui| {
                                ui.set_width((inner_w - 16.0).max(200.0));
                                if self.privacy_shield.allowed_sources.is_empty() {
                                    ui.label(
                                        RichText::new(
                                            "No allowed sources selected — stream will stay shielded until you add one below.",
                                        )
                                        .size(11.5)
                                        .color(theme::WARN),
                                    );
                                } else {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                                        for (idx, src) in self
                                            .privacy_shield
                                            .allowed_sources
                                            .iter()
                                            .enumerate()
                                        {
                                            egui::Frame::new()
                                                .fill(theme::ELEVATED)
                                                .stroke(Stroke::new(1.0, theme::OK))
                                                .corner_radius(CornerRadius::same(6))
                                                .inner_margin(egui::Margin::symmetric(8, 4))
                                                .show(ui, |ui| {
                                                    ui.horizontal(|ui| {
                                                        ui.spacing_mut().item_spacing.x = 6.0;
                                                        ui.label(
                                                            RichText::new(src)
                                                                .strong()
                                                                .size(12.0)
                                                                .color(theme::INK),
                                                        );
                                                        if ui
                                                            .small_button("Remove")
                                                            .clicked()
                                                        {
                                                            remove_idx = Some(idx);
                                                        }
                                                    });
                                                });
                                        }
                                    });
                                }
                            });
                        if let Some(idx) = remove_idx {
                            self.privacy_shield.remove_source(idx);
                            changed = true;
                        }

                        ui.add_space(10.0);

                        // Custom window title quick-add input
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let edit_w = (inner_w - 92.0).max(160.0);
                            let resp = ui.add_sized(
                                egui::vec2(edit_w, 28.0),
                                egui::TextEdit::singleline(&mut self.privacy_add_draft)
                                    .hint_text("Type a game or window name (e.g. VALORANT, Discord)..."),
                            );
                            let submit = resp.lost_focus()
                                && ctx.input(|i| i.key_pressed(egui::Key::Enter));
                            if (ui
                                .add_sized(egui::vec2(82.0, 28.0), egui::Button::new("Add Source"))
                                .clicked()
                                || submit)
                                && self.privacy_shield.add_source(&self.privacy_add_draft)
                            {
                                self.privacy_shield.enabled = true;
                                self.privacy_add_draft.clear();
                                changed = true;
                            }
                        });

                        ui.add_space(8.0);
                        ui.label(
                            RichText::new("CLICK OPEN WINDOWS TO ALLOW OR EXCLUDE")
                                .strong()
                                .size(11.0)
                                .color(theme::MUTED),
                        );
                        ui.add_space(4.0);

                        // Section 2: Add-Source-style 2-column open window preview grid
                        let grid_h = (ui.available_height() - 4.0).max(120.0);
                        let cols = 2usize;
                        let gap = 10.0;
                        let card_w = ((inner_w - gap - 14.0) / cols as f32).max(180.0);
                        egui::ScrollArea::vertical()
                            .id_salt("privacy_windows_grid")
                            .max_height(grid_h)
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(gap, gap);
                                let wins: Vec<_> = self
                                    .windows
                                    .iter()
                                    .filter(|w| !w.title.trim().is_empty())
                                    .cloned()
                                    .collect();
                                for chunk in wins.chunks(cols) {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = gap;
                                        for win in chunk {
                                            let clean_title = win.title.trim();
                                            let is_allowed =
                                                self.privacy_shield.contains(clean_title);
                                            let (tex, loading) =
                                                self.thumb_state(&ThumbKey::Window(win.hwnd));
                                            let sub = if is_allowed {
                                                format!("ALLOWED · {}", win.process_name)
                                            } else if win.process_name.is_empty() {
                                                "Excluded (click to allow)".to_owned()
                                            } else {
                                                format!("Excluded · {}", win.process_name)
                                            };
                                            let resp = widgets::source_preview_card(
                                                ui,
                                                tex,
                                                clean_title,
                                                &sub,
                                                card_w,
                                                is_allowed,
                                                loading,
                                            );
                                            if resp.clicked() {
                                                if is_allowed {
                                                    if let Some(pos) = self
                                                        .privacy_shield
                                                        .allowed_sources
                                                        .iter()
                                                        .position(|s| {
                                                            s.eq_ignore_ascii_case(clean_title)
                                                        })
                                                    {
                                                        self.privacy_shield.remove_source(pos);
                                                    }
                                                } else {
                                                    self.privacy_shield.add_source(clean_title);
                                                    self.privacy_shield.enabled = true;
                                                }
                                                changed = true;
                                            }
                                        }
                                    });
                                }
                                if self.windows.is_empty() {
                                    ui.label(
                                        RichText::new(
                                            "No open windows detected — click Refresh Windows or type a game name above.",
                                        )
                                        .size(12.0)
                                        .color(theme::MUTED),
                                    );
                                }
                            });
                    });
            });

        if refresh_now {
            self.windows = list_windows().unwrap_or_default();
            self.spawn_thumbnail_capture(false);
        }
        if changed {
            self.sync_gpu_direct_streams();
            let _ = self.save_studio_config();
        }
    }
}
