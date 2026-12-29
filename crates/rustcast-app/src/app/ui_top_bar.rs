//! Clean, uncluttered Apple-monochrome Top Bar & Bottom Status Bar for VantaCast.
//!
//! Designed so every control (`16:9 / 9:16`, `Output`, `Connect`, `Privacy`, `Chat HUD`,
//! telemetry, `Game Mode`, `Rail`) fits comfortably even at `1280x720` and `1440x1080` while LIVE
//! — zero clipping, zero stacked redundant status pills, zero arrows, zero emojis.

use super::{FastConnectTab, RustCastApp, SettingsTab, ViewportMode};
use crate::icons::{self, IconKind};
use crate::updater::UpdateState;
use crate::{theme, widgets};
use eframe::egui::{self, Color32, CornerRadius, Pos2, RichText, Stroke};
use rustcast_capture::list_windows;
use rustcast_chat::PlatformConnectionState;
use rustcast_output::TargetState;

impl RustCastApp {
    pub(super) fn draw_top_bar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("top_bar")
            .frame(
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .stroke(Stroke::new(1.0, theme::LINE))
                    .inner_margin(egui::Margin::symmetric(12, 8)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;

                    // 1. Unified live/rec/preview status pill (the native window title bar already shows the VantaCast brand mark!)
                    let mut has_status_pill = false;
                    if self.is_streaming() {
                        let (pill_text, pill_col) = self.build_stream_status_pill();
                        draw_status_pill(ui, &pill_text, pill_col);
                        has_status_pill = true;
                    } else if let Some(rec) = &self.recording_session {
                        let secs_total = rec.stats().elapsed_secs as u32;
                        draw_status_pill(
                            ui,
                            &format!("REC {:02}:{:02}", secs_total / 60, secs_total % 60),
                            theme::LIVE,
                        );
                        has_status_pill = true;
                    } else if self.is_capturing() {
                        draw_status_pill(ui, "PREVIEW", theme::OK);
                        has_status_pill = true;
                    }

                    if let Some(rep) = &self.replay_session {
                        let secs = (rep.stats().elapsed_secs as u32).min(30);
                        draw_status_pill(ui, &format!("CLIP {}s", secs), theme::WARN);
                        has_status_pill = true;
                    }

                    if has_status_pill {
                        ui.add_space(4.0);
                    }

                    // 2. Compact 16:9 / 9:16 screen switcher
                    let eff_mode = self.effective_viewport_mode();
                    let single_idx = if eff_mode == ViewportMode::VerticalOnly {
                        1
                    } else {
                        0
                    };
                    if let Some(chosen_idx) = widgets::segmented_control(
                        ui,
                        "viewport_mode_seg",
                        Some(IconKind::Monitor),
                        &["16:9", "9:16"],
                        single_idx,
                        self.viewport_mode_spring.value,
                        28.0,
                        40.0,
                    ) {
                        let next = if chosen_idx == 1 {
                            ViewportMode::VerticalOnly
                        } else {
                            ViewportMode::LandscapeOnly
                        };
                        self.set_viewport_mode(next);
                    }

                    // 3. Unified Display, Dual Preview & Output Resolution/FPS popover
                    let badge_label = match eff_mode {
                        ViewportMode::Dual => format!(
                            "Dual · {}/{}",
                            self.landscape_res.short_label(),
                            self.vertical_res.short_label()
                        ),
                        ViewportMode::LandscapeOnly => format!(
                            "{} · {}",
                            self.landscape_res.short_label(),
                            self.output_fps
                        ),
                        ViewportMode::VerticalOnly => format!(
                            "{} · {}",
                            self.vertical_res.short_label(),
                            self.output_fps
                        ),
                    };
                    let out_btn = widgets::top_pill_button(
                        ui,
                        IconKind::Gear,
                        &badge_label,
                        self.show_output_popover.then_some(theme::ACCENT),
                    )
                    .on_hover_text(
                        "Display selector, Dual 16:9 + 9:16 preview, output resolution, and FPS",
                    );
                    if out_btn.clicked() {
                        self.output_popover_anchor =
                            Pos2::new(out_btn.rect.left(), out_btn.rect.bottom() + 6.0);
                        self.show_output_popover = !self.show_output_popover;
                        if self.show_output_popover {
                            self.close_other_top_popovers("output");
                        }
                        self.output_popover_spring.set_target(
                            if self.show_output_popover { 1.0 } else { 0.0 },
                            self.reduced_motion,
                        );
                    }

                    // 4. Connect Channels (Chat & Stream Keys)
                    let any_chat_live = matches!(
                        self.chat_manager.twitch_status(),
                        PlatformConnectionState::Connected(_)
                    ) || matches!(
                        self.chat_manager.youtube_status(),
                        PlatformConnectionState::Connected(_)
                    ) || matches!(
                        self.chat_manager.kick_status(),
                        PlatformConnectionState::Connected(_)
                    ) || matches!(
                        self.chat_manager.tiktok_status(),
                        PlatformConnectionState::Connected(_)
                    );
                    let connect_btn = widgets::top_pill_button(
                        ui,
                        IconKind::Globe,
                        "Connect",
                        if self.show_fast_connect_popover {
                            Some(theme::ACCENT)
                        } else if any_chat_live {
                            Some(theme::OK)
                        } else {
                            None
                        },
                    )
                    .on_hover_text("Connect Twitch, TikTok, YouTube & Kick live chat or stream keys");
                    if connect_btn.clicked() {
                        if self.show_fast_connect_popover {
                            self.close_fast_connect();
                        } else {
                            self.close_other_top_popovers("connect");
                            self.open_fast_connect(
                                FastConnectTab::QuickChat,
                                Some(Pos2::new(
                                    connect_btn.rect.left(),
                                    connect_btn.rect.bottom() + 6.0,
                                )),
                            );
                        }
                    }

                    // 5. Multi-Source Privacy Shield (always visible, completely independent of Chat HUD!)
                    let priv_lbl = self.privacy_shield.badge_label();
                    let priv_btn = widgets::top_pill_button(
                        ui,
                        IconKind::Lock,
                        &priv_lbl,
                        if self.privacy_shield.enabled {
                            Some(theme::OK)
                        } else if self.show_privacy_popover {
                            Some(theme::ACCENT)
                        } else {
                            None
                        },
                    )
                    .on_hover_text(
                        "Privacy Shield: choose allowed games/windows for Primary Display; all other windows stay hidden on stream",
                    );
                    if priv_btn.clicked() {
                        self.show_privacy_popover = !self.show_privacy_popover;
                        if self.show_privacy_popover {
                            self.close_other_top_popovers("privacy");
                            self.windows = list_windows().unwrap_or_default();
                            self.spawn_thumbnail_capture();
                        }
                    }

                    // 6. 1-Monitor Transparent Chat HUD
                    let hud_btn = widgets::top_pill_button(
                        ui,
                        IconKind::Eye,
                        if self.chat_hud_cfg.enabled {
                            "HUD: On"
                        } else {
                            "Chat HUD"
                        },
                        if self.chat_hud_cfg.enabled {
                            Some(theme::OK)
                        } else if self.show_hud_popover {
                            Some(theme::ACCENT)
                        } else {
                            None
                        },
                    )
                    .on_hover_text("1-monitor transparent floating chat overlay");
                    if hud_btn.clicked() {
                        self.hud_popover_anchor =
                            Pos2::new(hud_btn.rect.left(), hud_btn.rect.bottom() + 6.0);
                        self.show_hud_popover = !self.show_hud_popover;
                        if self.show_hud_popover {
                            self.close_other_top_popovers("hud");
                        }
                        self.hud_popover_spring.set_target(
                            if self.show_hud_popover { 1.0 } else { 0.0 },
                            self.reduced_motion,
                        );
                    }

                    // 7. Right-aligned compact studio toggles + telemetry
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;

                        if widgets::top_pill_button(
                            ui,
                            IconKind::Sidebar,
                            "Rail",
                            self.show_creator_rail.then_some(theme::ACCENT),
                        )
                        .on_hover_text("Toggle Alerts & Live Chat Rail")
                        .clicked()
                        {
                            self.show_creator_rail = !self.show_creator_rail;
                        }

                        if widgets::top_pill_button(
                            ui,
                            if self.gaming_mode {
                                IconKind::EyeOff
                            } else {
                                IconKind::Eye
                            },
                            if self.gaming_mode { "Game: On" } else { "Game Mode" },
                            self.gaming_mode.then_some(theme::OK),
                        )
                        .on_hover_text(
                            "Pause UI preview for 0% GPU impact while gaming (auto-activates when tabbed into games)",
                        )
                        .clicked()
                        {
                            self.set_gaming_mode(!self.gaming_mode);
                        }

                        // Compact telemetry pill (shows DROP only when > 0; tightly sized without stretching)
                        let dropped = self.total_dropped();
                        let fps_str = format!("{:4.1} FPS", self.metrics.fps());
                        let ms_str = format!("{:4.1} ms", self.metrics.avg_latency_ms());
                        let drop_str = (dropped > 0).then(|| format!("DROP {}", dropped));
                        egui::Frame::new()
                            .fill(theme::ELEVATED)
                            .stroke(Stroke::new(1.0, theme::LINE))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(egui::Margin::symmetric(8, 4))
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.x = 5.0;
                                // Parent is right-to-left, so emit rightmost element first for compact exact width
                                if let Some(ds) = drop_str {
                                    ui.label(
                                        RichText::new(ds)
                                            .monospace()
                                            .size(11.5)
                                            .color(theme::WARN),
                                    );
                                    ui.label(RichText::new("|").color(theme::LINE));
                                }
                                ui.label(
                                    RichText::new(ms_str)
                                        .monospace()
                                        .size(11.5)
                                        .color(theme::INK),
                                );
                                ui.label(RichText::new("|").color(theme::LINE));
                                ui.label(
                                    RichText::new(fps_str)
                                        .monospace()
                                        .size(11.5)
                                        .color(if self.is_capturing() {
                                            theme::OK
                                        } else {
                                            theme::MUTED
                                        }),
                                );
                            });
                    });
                });
            });
    }

    fn close_other_top_popovers(&mut self, keep: &str) {
        if keep != "output" {
            self.show_output_popover = false;
            self.output_popover_spring.set_target(0.0, self.reduced_motion);
        }
        if keep != "hud" {
            self.show_hud_popover = false;
            self.hud_popover_spring.set_target(0.0, self.reduced_motion);
        }
        if keep != "privacy" {
            self.show_privacy_popover = false;
        }
        if keep != "connect" {
            self.close_fast_connect();
        }
        self.show_framing_popover = false;
        self.framing_popover_spring.set_target(0.0, self.reduced_motion);
    }

    fn build_stream_status_pill(&self) -> (String, Color32) {
        let mut live_n = 0usize;
        let mut reconn_n = 0usize;
        let mut delay_rem_max = 0u32;
        let mut delay_tot_max = 0u32;
        let mut total_n = 0usize;
        let mut secs_total = 0u32;
        for sess in [
            self.stream_session_landscape.as_ref(),
            self.stream_session_vertical.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            let st = sess.stats();
            secs_total = secs_total.max(st.elapsed_secs as u32);
            total_n += st.targets.len();
            for t in &st.targets {
                match t.state {
                    TargetState::Live => live_n += 1,
                    TargetState::BufferingDelay {
                        remaining_secs,
                        total_secs,
                    } => {
                        delay_rem_max = delay_rem_max.max(remaining_secs);
                        delay_tot_max = delay_tot_max.max(total_secs);
                    }
                    TargetState::Reconnecting(_) | TargetState::Error(_) => reconn_n += 1,
                    _ => {}
                }
            }
        }
        let mm = secs_total / 60;
        let ss = secs_total % 60;
        if self.test_stream_active {
            (format!("TEST {:02}:{:02}", mm, ss), theme::WARN)
        } else if live_n > 0 && reconn_n == 0 {
            (format!("LIVE {}/{} · {:02}:{:02}", live_n, total_n, mm, ss), theme::LIVE)
        } else if live_n > 0 {
            (format!("LIVE {}/{} · {:02}:{:02}", live_n, total_n, mm, ss), theme::WARN)
        } else if delay_tot_max > 0 {
            (format!("DELAY {}s", delay_rem_max), theme::WARN)
        } else if reconn_n > 0 {
            (format!("RETRYING {:02}:{:02}", mm, ss), theme::WARN)
        } else {
            (format!("CONNECTING {:02}:{:02}", mm, ss), theme::WARN)
        }
    }

    pub(super) fn draw_status_bar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("status_bar")
            .frame(
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .stroke(Stroke::new(1.0, theme::LINE))
                    .inner_margin(egui::Margin::symmetric(12, 5)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let dot_color = if self.test_stream_active {
                        theme::WARN
                    } else if self.is_streaming() || self.recording_session.is_some() {
                        theme::LIVE
                    } else if self.is_capturing() {
                        theme::OK
                    } else {
                        theme::MUTED
                    };
                    icons::status_dot(ui, 3.5, dot_color);
                    let status = if self.is_streaming() {
                        let mut secs_total = 0u32;
                        let mut summary: Vec<String> = Vec::new();
                        let mut enc_name = self.hw_encoder_name.clone();
                        for (tag, sess) in [
                            ("16:9", self.stream_session_landscape.as_ref()),
                            ("9:16", self.stream_session_vertical.as_ref()),
                        ] {
                            if let Some(s) = sess {
                                let st = s.stats();
                                secs_total = secs_total.max(st.elapsed_secs as u32);
                                enc_name = st.encoder_name;
                                for t in st.targets {
                                    let entry = if self.test_stream_active {
                                        format!(
                                            "Private (No VOD) {:.0}k · {} frames",
                                            t.bitrate_kbps, t.video_frames_sent
                                        )
                                    } else {
                                        match &t.state {
                                            TargetState::Live => format!(
                                                "{}({}) Live {:.0}k",
                                                t.platform.short_code(),
                                                tag,
                                                t.bitrate_kbps
                                            ),
                                            TargetState::BufferingDelay {
                                                remaining_secs, ..
                                            } => format!(
                                                "{}({}) Delay {}s",
                                                t.platform.short_code(),
                                                tag,
                                                remaining_secs
                                            ),
                                            TargetState::Connecting => {
                                                format!("{}({}) Connecting", t.platform.short_code(), tag)
                                            }
                                            TargetState::Reconnecting(_) => {
                                                format!("{}({}) Retrying", t.platform.short_code(), tag)
                                            }
                                            TargetState::Error(_) => {
                                                format!("{}({}) Error", t.platform.short_code(), tag)
                                            }
                                            TargetState::Idle => {
                                                format!("{}({}) Idle", t.platform.short_code(), tag)
                                            }
                                        }
                                    };
                                    summary.push(entry);
                                }
                            }
                        }
                        let prefix = if self.test_stream_active {
                            "TEST STREAM"
                        } else {
                            "LIVE"
                        };
                        format!(
                            "{} {:02}:{:02} · {} · {}",
                            prefix,
                            secs_total / 60,
                            secs_total % 60,
                            summary.join(" | "),
                            enc_name
                        )
                    } else if let Some(rec) = &self.recording_session {
                        let st = rec.stats();
                        let mins = (st.elapsed_secs as u32) / 60;
                        let secs = (st.elapsed_secs as u32) % 60;
                        format!(
                            "REC {:02}:{:02} · {} ({:.1} ms/frame · drop {})",
                            mins, secs, self.hw_encoder_name, st.avg_encode_ms, st.dropped_frames
                        )
                    } else if self.replay_session.is_some() {
                        format!("SAVE LAST 30S READY · {}", self.hw_encoder_name)
                    } else if self.is_capturing() && self.gaming_mode {
                        format!("CAPTURE ACTIVE · GAMING MODE · {}", self.hw_encoder_name)
                    } else if self.is_capturing() {
                        format!("GPU COMPOSITOR ACTIVE · {}", self.hw_encoder_name)
                    } else {
                        format!("IDLE · HW ENCODER: {}", self.hw_encoder_name)
                    };
                    ui.label(RichText::new(status).monospace().size(11.5).color(theme::MUTED));

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;

                        // On-demand Updater pill (zero background polling while in-game)
                        let (upd_label, upd_accent, upd_enabled) = match &self.updater.state {
                            UpdateState::Idle => ("Check Updates".to_owned(), None, true),
                            UpdateState::Checking => ("Checking...".to_owned(), None, false),
                            UpdateState::UpToDate { .. } => {
                                ("Up to Date".to_owned(), Some(theme::OK), true)
                            }
                            UpdateState::Available { release, .. } => (
                                format!("Update Ready ({})", release.tag_name),
                                Some(theme::ACCENT),
                                true,
                            ),
                            UpdateState::Downloading {
                                downloaded_bytes,
                                total_bytes,
                                ..
                            } => {
                                let pct = if *total_bytes > 0 {
                                    ((*downloaded_bytes as f64 / *total_bytes as f64) * 100.0)
                                        .clamp(0.0, 100.0) as u32
                                } else {
                                    0
                                };
                                (format!("Updating {}%", pct), Some(theme::ACCENT), false)
                            }
                            UpdateState::Restarting { .. } => {
                                ("Restarting...".to_owned(), Some(theme::OK), false)
                            }
                            UpdateState::Error(_) => {
                                ("Retry Update".to_owned(), Some(theme::WARN), true)
                            }
                        };
                        let upd_fill = match upd_accent {
                            Some(col) => Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), 28),
                            None => theme::ELEVATED,
                        };
                        let upd_stroke = upd_accent.unwrap_or(theme::LINE);
                        let upd_text_col = if upd_accent == Some(theme::ACCENT) {
                            Color32::WHITE
                        } else {
                            theme::INK
                        };
                        let upd_resp = ui
                            .add_enabled(
                                upd_enabled,
                                egui::Button::new(
                                    RichText::new(upd_label)
                                        .size(11.0)
                                        .strong()
                                        .color(upd_text_col),
                                )
                                .fill(upd_fill)
                                .stroke(Stroke::new(1.0, upd_stroke))
                                .corner_radius(CornerRadius::same(10)),
                            )
                            .on_hover_text(
                                "Check GitHub Releases for a newer VantaCast build (zero background polling)",
                            );
                        if upd_resp.clicked() {
                            if matches!(self.updater.state, UpdateState::Available { .. }) {
                                self.settings_tab = SettingsTab::HotkeysStorage;
                                self.show_settings_modal = true;
                            } else {
                                self.updater.start_check();
                            }
                        }

                        let ldim = self.landscape_res.dimensions();
                        let vdim = self.vertical_res.dimensions();
                        let res_text = match self.effective_viewport_mode() {
                            ViewportMode::Dual => format!(
                                "RAM {:.0} MB · 16:9 {}x{} + 9:16 {}x{} @ {}fps",
                                self.ram_mb, ldim[0], ldim[1], vdim[0], vdim[1], self.output_fps
                            ),
                            ViewportMode::LandscapeOnly => format!(
                                "RAM {:.0} MB · 16:9 {}x{} @ {}fps",
                                self.ram_mb, ldim[0], ldim[1], self.output_fps
                            ),
                            ViewportMode::VerticalOnly => format!(
                                "RAM {:.0} MB · 9:16 {}x{} @ {}fps",
                                self.ram_mb, vdim[0], vdim[1], self.output_fps
                            ),
                        };
                        ui.label(
                            RichText::new(res_text)
                                .monospace()
                                .size(11.5)
                                .color(theme::MUTED),
                        );
                    });
                });
            });
    }
}

fn draw_status_pill(ui: &mut egui::Ui, text: &str, col: Color32) {
    egui::Frame::new()
        .fill(Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), 34))
        .stroke(Stroke::new(1.0, col))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                icons::status_dot(ui, 3.5, col);
                ui.label(
                    RichText::new(text)
                        .monospace()
                        .strong()
                        .size(11.0)
                        .color(Color32::WHITE),
                );
            });
        });
}
