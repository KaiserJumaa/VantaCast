//! Fast Connect Channels popover (Quick Chat + Stream Keys) and Pre-Flight Go-Live Broadcast modal.

use super::{FastConnectTab, RustCastApp, SettingsTab, stream_platform_color};
use crate::connect;
use crate::icons::{self, IconKind};
use crate::layout;
use crate::theme;
use crate::widgets;
use eframe::egui::{self, Color32, CornerRadius, Pos2, RichText, Stroke};
use rustcast_audio::AudioDeviceKind;
use rustcast_chat::{ChatPlatform, PlatformConnectionState};
use rustcast_core::{CanvasTarget, LandscapeResolution, LayerFitMode};
use rustcast_output::StreamPlatform;

impl RustCastApp {
    /// Anchored 1-click Fast Connect Channel popover (Quick Chat with zero auth code +
    /// direct Stream Key dashboard shortcuts + 1-click clipboard Paste).
    pub(super) fn draw_fast_connect_popover(&mut self, ctx: &egui::Context) {
        let anim_t = self.fast_connect_spring.value.clamp(0.0, 1.0);
        if !self.show_fast_connect_popover && anim_t <= 0.01 {
            return;
        }
        let interactive = self.show_fast_connect_popover && !self.show_tikfinity_confirm_modal;
        if interactive && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.close_fast_connect();
            return;
        }

        let vp = ctx.content_rect();
        let mut dismiss = false;
        let can_dismiss_scrim = interactive && !self.fast_connect_just_opened;
        egui::Area::new(egui::Id::unique("fast_connect_scrim"))
            .order(egui::Order::Middle)
            .fixed_pos(vp.min)
            .interactable(can_dismiss_scrim)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(vp.size(), egui::Sense::click());
                ui.painter().rect_filled(
                    rect,
                    0.0,
                    Color32::from_rgba_unmultiplied(0, 0, 0, (120.0 * anim_t) as u8),
                );
                if can_dismiss_scrim && resp.clicked() {
                    dismiss = true;
                }
            });

        if dismiss {
            self.close_fast_connect();
            return;
        }

        let pop_w = 430.0f32.min(vp.width() - 24.0);
        let slide_y = if self.reduced_motion {
            0.0
        } else {
            (1.0 - anim_t) * -10.0
        };
        let pos_x = self
            .fast_connect_anchor
            .x
            .clamp(vp.left() + 12.0, (vp.right() - pop_w - 12.0).max(vp.left() + 12.0));
        let pos_y = (self.fast_connect_anchor.y + slide_y)
            .clamp(vp.top() + 10.0, (vp.bottom() - 440.0).max(vp.top() + 10.0));

        let mut toast_msg: Option<String> = None;
        let mut save_needed = false;
        let mut jump_to_settings: Option<SettingsTab> = None;

        egui::Area::new(egui::Id::unique("fast_connect_popover"))
            .order(egui::Order::Foreground)
            .fixed_pos(Pos2::new(pos_x, pos_y))
            .interactable(interactive)
            .show(ctx, |ui| {
                ui.multiply_opacity(anim_t);
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .stroke(Stroke::new(1.0, theme::TWITCH))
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

                        // Header
                        ui.horizontal(|ui| {
                            icons::draw(ui, IconKind::Bolt, 15.0, theme::TWITCH);
                            ui.label(
                                RichText::new("Fast Connect Channels")
                                    .strong()
                                    .size(14.0)
                                    .color(theme::INK),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button("Close").clicked() {
                                        self.close_fast_connect();
                                    }
                                    if ui
                                        .small_button("Full Settings")
                                        .on_hover_text("Open full VantaCast Studio Settings")
                                        .clicked()
                                    {
                                        jump_to_settings = Some(match self.fast_connect_tab {
                                            FastConnectTab::QuickChat => SettingsTab::LiveChat,
                                            FastConnectTab::StreamKeys => SettingsTab::MultiStream,
                                        });
                                    }
                                },
                            );
                        });
                        ui.add_space(6.0);

                        // Spring segmented mode tabs: Quick Chat | Stream Keys
                        if let Some(idx) = widgets::segmented_control(
                            ui,
                            "fast_connect_tabs",
                            None,
                            &["Quick Chat (No Auth)", "Stream Keys (Go Live)"],
                            self.fast_connect_tab.index(),
                            self.fast_connect_tab_spring.value,
                            30.0,
                            (inner_w - 10.0) * 0.5,
                        ) {
                            self.fast_connect_tab = FastConnectTab::from_index(idx);
                            self.fast_connect_tab_spring
                                .set_target(idx as f32, self.reduced_motion);
                        }
                        ui.add_space(8.0);
                        ui.separator();
                        ui.add_space(6.0);

                        match self.fast_connect_tab {
                            FastConnectTab::QuickChat => {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(
                                            "Type your channel name and hit Enter — zero login or auth code needed to read Twitch, YouTube & Kick live chat.",
                                        )
                                        .size(11.0)
                                        .color(theme::MUTED),
                                    )
                                    .wrap(),
                                );
                                ui.add_space(8.0);

                                // 1. Twitch Instant Chat
                                let tw_status = self.chat_manager.twitch_status();
                                let tw_connected =
                                    !matches!(tw_status, PlatformConnectionState::Disconnected);
                                egui::Frame::new()
                                    .fill(theme::ELEVATED)
                                    .stroke(Stroke::new(
                                        1.0,
                                        if tw_connected {
                                            theme::TWITCH
                                        } else {
                                            theme::LINE
                                        },
                                    ))
                                    .corner_radius(CornerRadius::same(7))
                                    .inner_margin(egui::Margin::same(8))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            icons::draw_chat_platform_logo(
                                                ui,
                                                ChatPlatform::Twitch,
                                                18.0,
                                            );
                                            let tw_edit = ui.add_sized(
                                                egui::vec2((inner_w - 128.0).max(150.0), 28.0),
                                                egui::TextEdit::singleline(
                                                    &mut self.twitch_channel_draft,
                                                )
                                                .hint_text("Twitch channel (e.g. yourname)"),
                                            );
                                            if self.fast_connect_just_opened {
                                                tw_edit.request_focus();
                                                self.fast_connect_just_opened = false;
                                            }
                                            let hit_enter = tw_edit.lost_focus()
                                                && ctx.input(|i| i.key_pressed(egui::Key::Enter));
                                            if tw_connected && !hit_enter {
                                                if ui
                                                    .add_sized(
                                                        egui::vec2(82.0, 28.0),
                                                        egui::Button::new("Disconnect"),
                                                    )
                                                    .clicked()
                                                {
                                                    self.chat_manager.disconnect_twitch();
                                                    toast_msg =
                                                        Some("Disconnected Twitch chat".to_owned());
                                                }
                                            } else if ui
                                                .add_sized(
                                                    egui::vec2(82.0, 28.0),
                                                    egui::Button::new(
                                                        RichText::new("Connect")
                                                            .strong()
                                                            .color(Color32::WHITE),
                                                    )
                                                    .fill(theme::TWITCH),
                                                )
                                                .clicked()
                                                || hit_enter
                                            {
                                                match self.chat_manager.connect_twitch(
                                                    &self.twitch_channel_draft,
                                                    Some(&self.twitch_username_draft),
                                                    Some(&self.twitch_oauth_draft),
                                                ) {
                                                    Ok(()) => {
                                                        self.auto_connect_chat = true;
                                                        save_needed = true;
                                                        toast_msg = Some(
                                                            "Connected & saved Twitch live chat (auto-connects on launch)"
                                                                .to_owned(),
                                                        );
                                                    }
                                                    Err(e) => toast_msg = Some(e.to_string()),
                                                }
                                            }
                                        });
                                        ui.add_space(4.0);
                                        let auth_busy = self.is_twitch_oauth_flow_active();
                                        let mut start_tw_auth = false;
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new("Auth (Follows & Reply):")
                                                    .size(10.5)
                                                    .color(theme::MUTED),
                                            );
                                            if ui
                                                .add_enabled(
                                                    !auth_busy,
                                                    egui::Button::new(if auth_busy {
                                                        "Waiting in browser..."
                                                    } else {
                                                        "Get Twitch Auth"
                                                    })
                                                    .small(),
                                                )
                                                .on_hover_text(
                                                    "Opens fresh 1-click VantaCast Twitch Auth (Follow alerts, Chat reply, Title sync) — click Authorize and VantaCast receives it automatically",
                                                )
                                                .clicked()
                                            {
                                                start_tw_auth = true;
                                            }
                                            if ui
                                                .small_button("Paste Token")
                                                .on_hover_text(
                                                    "Paste Access Token from clipboard & reconnect Twitch (auto-adds oauth: prefix)",
                                                )
                                                .clicked()
                                            {
                                                if let Some(tok) = connect::read_clipboard_text()
                                                    .and_then(|s| {
                                                        connect::normalize_twitch_oauth_token(&s)
                                                    })
                                                {
                                                    self.twitch_oauth_draft = tok;
                                                    self.auto_connect_chat = true;
                                                    save_needed = true;
                                                    if !self.twitch_channel_draft.trim().is_empty() {
                                                        if self.twitch_username_draft.trim().is_empty() {
                                                            self.twitch_username_draft =
                                                                self.twitch_channel_draft.clone();
                                                        }
                                                        let _ = self.chat_manager.connect_twitch(
                                                            &self.twitch_channel_draft,
                                                            Some(&self.twitch_username_draft),
                                                            Some(&self.twitch_oauth_draft),
                                                        );
                                                        toast_msg = Some(
                                                            "Saved Twitch Auth securely to your PC & connected live chat + Follow alerts"
                                                                .to_owned(),
                                                        );
                                                    } else {
                                                        self.trigger_twitch_login_resolve();
                                                        toast_msg = Some(
                                                            "Saved Twitch token — auto-detecting channel & connecting chat..."
                                                                .to_owned(),
                                                        );
                                                    }
                                                } else {
                                                    toast_msg = Some(
                                                        "Clipboard empty — click Get Twitch Auth first"
                                                            .to_owned(),
                                                    );
                                                }
                                            }
                                        });
                                        if start_tw_auth {
                                            self.start_twitch_oauth_flow();
                                        }
                                    });

                                ui.add_space(6.0);

                                // 2. YouTube Instant Chat
                                let yt_connected = !matches!(
                                    self.chat_manager.youtube_status(),
                                    PlatformConnectionState::Disconnected
                                );
                                egui::Frame::new()
                                    .fill(theme::ELEVATED)
                                    .stroke(Stroke::new(
                                        1.0,
                                        if yt_connected {
                                            theme::YOUTUBE
                                        } else {
                                            theme::LINE
                                        },
                                    ))
                                    .corner_radius(CornerRadius::same(7))
                                    .inner_margin(egui::Margin::same(8))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            icons::draw_chat_platform_logo(
                                                ui,
                                                ChatPlatform::YouTube,
                                                18.0,
                                            );
                                            let yt_edit = ui.add_sized(
                                                egui::vec2((inner_w - 128.0).max(150.0), 28.0),
                                                egui::TextEdit::singleline(
                                                    &mut self.youtube_channel_draft,
                                                )
                                                .hint_text("YouTube @handle or live URL"),
                                            );
                                            let hit_enter = yt_edit.lost_focus()
                                                && ctx.input(|i| i.key_pressed(egui::Key::Enter));
                                            if yt_connected && !hit_enter {
                                                if ui
                                                    .add_sized(
                                                        egui::vec2(82.0, 28.0),
                                                        egui::Button::new("Disconnect"),
                                                    )
                                                    .clicked()
                                                {
                                                    self.chat_manager.disconnect_youtube();
                                                    toast_msg = Some(
                                                        "Disconnected YouTube chat".to_owned(),
                                                    );
                                                }
                                            } else if ui
                                                .add_sized(
                                                    egui::vec2(82.0, 28.0),
                                                    egui::Button::new("Connect"),
                                                )
                                                .clicked()
                                                || hit_enter
                                            {
                                                match self
                                                    .chat_manager
                                                    .connect_youtube(&self.youtube_channel_draft)
                                                {
                                                    Ok(()) => {
                                                        self.auto_connect_chat = true;
                                                        save_needed = true;
                                                        toast_msg = Some(
                                                            "Connected & saved YouTube live chat (auto-connects on launch)"
                                                                .to_owned(),
                                                        );
                                                    }
                                                    Err(e) => toast_msg = Some(e.to_string()),
                                                }
                                            }
                                        });
                                    });

                                ui.add_space(6.0);

                                // 3. Kick Instant Chat
                                let kk_connected = !matches!(
                                    self.chat_manager.kick_status(),
                                    PlatformConnectionState::Disconnected
                                );
                                egui::Frame::new()
                                    .fill(theme::ELEVATED)
                                    .stroke(Stroke::new(
                                        1.0,
                                        if kk_connected {
                                            theme::KICK
                                        } else {
                                            theme::LINE
                                        },
                                    ))
                                    .corner_radius(CornerRadius::same(7))
                                    .inner_margin(egui::Margin::same(8))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            icons::draw_chat_platform_logo(
                                                ui,
                                                ChatPlatform::Kick,
                                                18.0,
                                            );
                                            let kk_edit = ui.add_sized(
                                                egui::vec2((inner_w - 128.0).max(150.0), 28.0),
                                                egui::TextEdit::singleline(
                                                    &mut self.kick_channel_draft,
                                                )
                                                .hint_text("Kick channel (e.g. yourname)"),
                                            );
                                            let hit_enter = kk_edit.lost_focus()
                                                && ctx.input(|i| i.key_pressed(egui::Key::Enter));
                                            if kk_connected && !hit_enter {
                                                if ui
                                                    .add_sized(
                                                        egui::vec2(82.0, 28.0),
                                                        egui::Button::new("Disconnect"),
                                                    )
                                                    .clicked()
                                                {
                                                    self.chat_manager.disconnect_kick();
                                                    toast_msg =
                                                        Some("Disconnected Kick chat".to_owned());
                                                }
                                            } else if ui
                                                .add_sized(
                                                    egui::vec2(82.0, 28.0),
                                                    egui::Button::new("Connect"),
                                                )
                                                .clicked()
                                                || hit_enter
                                            {
                                                match self
                                                    .chat_manager
                                                    .connect_kick(&self.kick_channel_draft)
                                                {
                                                    Ok(()) => {
                                                        self.auto_connect_chat = true;
                                                        save_needed = true;
                                                        toast_msg = Some(
                                                            "Connected & saved Kick live chat (auto-connects on launch)"
                                                                .to_owned(),
                                                        );
                                                    }
                                                    Err(e) => toast_msg = Some(e.to_string()),
                                                }
                                            }
                                        });
                                    });

                                ui.add_space(6.0);

                                // 4. TikTok 1-Click TikFinity Relay
                                let tt_connected = !matches!(
                                    self.chat_manager.tiktok_status(),
                                    PlatformConnectionState::Disconnected
                                );
                                egui::Frame::new()
                                    .fill(theme::ELEVATED)
                                    .stroke(Stroke::new(
                                        1.0,
                                        if tt_connected {
                                            theme::TIKTOK
                                        } else {
                                            theme::LINE
                                        },
                                    ))
                                    .corner_radius(CornerRadius::same(7))
                                    .inner_margin(egui::Margin::same(8))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            icons::draw_chat_platform_logo(
                                                ui,
                                                ChatPlatform::TikTok,
                                                18.0,
                                            );
                                            ui.label(
                                                RichText::new("TikTok Live (TikFinity Relay)")
                                                    .size(12.0)
                                                    .color(theme::INK),
                                            );
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if tt_connected {
                                                        if ui
                                                            .add_sized(
                                                                egui::vec2(82.0, 26.0),
                                                                egui::Button::new("Disconnect"),
                                                            )
                                                            .clicked()
                                                        {
                                                            self.chat_manager.disconnect_tiktok();
                                                            toast_msg = Some(
                                                                "Disconnected TikTok relay"
                                                                    .to_owned(),
                                                            );
                                                        }
                                                    } else if ui
                                                        .add_sized(
                                                            egui::vec2(108.0, 26.0),
                                                            egui::Button::new("Connect TikTok"),
                                                        )
                                                        .clicked()
                                                    {
                                                        self.show_tikfinity_confirm_modal = true;
                                                    }
                                                },
                                            );
                                        });
                                    });
                            }
                            FastConnectTab::StreamKeys => {
                                self.fast_connect_just_opened = false;
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(
                                            "Click 'Get Key' to open your platform's Stream Key page, copy it, then click 'Paste Key'.",
                                        )
                                        .size(11.0)
                                        .color(theme::MUTED),
                                    )
                                    .wrap(),
                                );
                                ui.add_space(8.0);

                                let is_live = self.is_streaming();
                                let mut auto_chat_platforms: Vec<StreamPlatform> = Vec::new();
                                for target in self.stream_targets.iter_mut().take(4) {
                                    let has_key = !target.stream_key.trim().is_empty();
                                    let plat_col = stream_platform_color(target.platform);
                                    let plat = target.platform;
                                    egui::Frame::new()
                                        .fill(theme::ELEVATED)
                                        .stroke(Stroke::new(
                                            1.0,
                                            if target.enabled && has_key {
                                                plat_col
                                            } else {
                                                theme::LINE
                                            },
                                        ))
                                        .corner_radius(CornerRadius::same(7))
                                        .inner_margin(egui::Margin::same(8))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.add_enabled(
                                                    !is_live,
                                                    egui::Checkbox::without_text(
                                                        &mut target.enabled,
                                                    ),
                                                );
                                                icons::draw_stream_platform_logo(
                                                    ui,
                                                    target.platform,
                                                    18.0,
                                                );
                                                ui.label(
                                                    RichText::new(&target.name)
                                                        .strong()
                                                        .size(12.5)
                                                        .color(theme::INK),
                                                );
                                                ui.label(
                                                    RichText::new(target.canvas.short_label())
                                                        .monospace()
                                                        .size(10.0)
                                                        .color(if target.canvas
                                                            == CanvasTarget::Vertical
                                                        {
                                                            theme::TIKTOK
                                                        } else {
                                                            theme::TWITCH
                                                        }),
                                                );
                                                if has_key {
                                                    ui.label(
                                                        RichText::new("READY")
                                                            .monospace()
                                                            .strong()
                                                            .size(10.0)
                                                            .color(theme::OK),
                                                    );
                                                }
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        if let Some(url) =
                                                            connect::platform_stream_key_url(
                                                                target.platform,
                                                            )
                                                            && ui
                                                                .small_button("Get Key")
                                                                .on_hover_text(format!(
                                                                    "Open {} Stream Key dashboard directly",
                                                                    target.name
                                                                ))
                                                                .clicked()
                                                        {
                                                            match connect::open_url_in_browser(url)
                                                            {
                                                                Ok(()) => {
                                                                    toast_msg = Some(format!(
                                                                        "Opened {} stream settings — copy key & click Paste Key",
                                                                        target.name
                                                                    ));
                                                                }
                                                                Err(e) => toast_msg = Some(e),
                                                            }
                                                        }
                                                        if ui
                                                            .add_enabled(
                                                                !is_live,
                                                                egui::Button::new(
                                                                    RichText::new("Paste Key")
                                                                        .size(11.0)
                                                                        .color(theme::ACCENT),
                                                                )
                                                                .small(),
                                                            )
                                                            .on_hover_text(
                                                                "Paste stream key from clipboard, save, and auto-connect live chat",
                                                            )
                                                            .clicked()
                                                        {
                                                            if let Some(clip) =
                                                                connect::read_clipboard_text()
                                                            {
                                                                target.stream_key = clip;
                                                                target.enabled = true;
                                                                save_needed = true;
                                                                auto_chat_platforms.push(plat);
                                                                toast_msg = Some(format!(
                                                                    "Saved {} stream key & auto-connected chat!",
                                                                    target.name
                                                                ));
                                                            } else {
                                                                toast_msg = Some(
                                                                    "Clipboard empty — click Get Key and copy your stream key"
                                                                        .to_owned(),
                                                                );
                                                            }
                                                        }
                                                    },
                                                );
                                            });
                                            // Inline saved Chat Channel handle right under Stream Key so linking either
                                            // automatically saves & connects live chat without switching tabs!
                                            let chat_draft_opt = match plat {
                                                StreamPlatform::Twitch => Some((
                                                    &mut self.twitch_channel_draft,
                                                    "Twitch username (auto-connects & saves chat)",
                                                )),
                                                StreamPlatform::YouTube => Some((
                                                    &mut self.youtube_channel_draft,
                                                    "YouTube @handle or live URL (auto-connects chat)",
                                                )),
                                                StreamPlatform::Kick => Some((
                                                    &mut self.kick_channel_draft,
                                                    "Kick channel name (auto-connects chat)",
                                                )),
                                                _ => None,
                                            };
                                            if let Some((draft, hint_txt)) = chat_draft_opt {
                                                ui.add_space(4.0);
                                                ui.horizontal(|ui| {
                                                    ui.label(
                                                        RichText::new("Chat:")
                                                            .size(10.5)
                                                            .color(theme::MUTED),
                                                    );
                                                    let resp = ui.add_sized(
                                                        egui::vec2((inner_w - 110.0).max(140.0), 22.0),
                                                        egui::TextEdit::singleline(draft)
                                                            .hint_text(hint_txt),
                                                    );
                                                    let hit_enter = resp.lost_focus()
                                                        && ctx.input(|i| i.key_pressed(egui::Key::Enter));
                                                    if (ui.small_button("Link").clicked() || hit_enter)
                                                        && !draft.trim().is_empty()
                                                    {
                                                        save_needed = true;
                                                        auto_chat_platforms.push(plat);
                                                        toast_msg = Some(format!(
                                                            "Saved & auto-connected {} chat!",
                                                            target.name
                                                        ));
                                                    }
                                                });
                                            }
                                            if let Some(hint) =
                                                connect::platform_key_hint(target.platform)
                                            {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(hint)
                                                            .size(10.0)
                                                            .color(theme::MUTED),
                                                    )
                                                    .wrap(),
                                                );
                                            }
                                        });
                                    ui.add_space(5.0);
                                }
                                for plat in auto_chat_platforms {
                                    self.auto_connect_chat_for_platform(plat);
                                }
                            }
                        }
                    });
            });

        if save_needed {
            let _ = self.save_studio_config();
        }
        if let Some(msg) = toast_msg {
            self.toast(msg);
        }
        if let Some(tab) = jump_to_settings {
            self.close_fast_connect();
            self.settings_tab = tab;
            self.show_settings_modal = true;
        }
    }

    /// Pre-Flight Go-Live Broadcast Setup modal: lets the streamer verify/edit Stream Name,
    /// Game/Genre, Tags, Language, per-platform targets (Twitch / TikTok / YouTube / Kick),
    /// Canvas routing (16:9 / 9:16), and Mic status right before going live.
    pub(super) fn draw_go_live_modal(&mut self, ctx: &egui::Context) {
        let anim_t = self.go_live_spring.value.clamp(0.0, 1.0);
        if !self.show_go_live_modal && anim_t <= 0.01 {
            return;
        }
        let interactive = self.show_go_live_modal;
        if interactive && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.close_go_live_modal();
            return;
        }

        let vp = ctx.content_rect();
        let can_dismiss_scrim = interactive && !self.go_live_just_opened;
        let mut dismiss = false;
        egui::Area::new(egui::Id::unique("go_live_backdrop_scrim"))
            .order(egui::Order::Middle)
            .fixed_pos(vp.min)
            .interactable(can_dismiss_scrim)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(vp.size(), egui::Sense::click());
                ui.painter().rect_filled(
                    rect,
                    0.0,
                    Color32::from_rgba_unmultiplied(0, 0, 0, (175.0 * anim_t) as u8),
                );
                if can_dismiss_scrim && resp.clicked() {
                    dismiss = true;
                }
            });

        if dismiss {
            self.close_go_live_modal();
            return;
        }

        let [modal_w, modal_h] = layout::compute_add_source_modal_size([vp.width(), vp.height()]);
        let slide_y = if self.reduced_motion {
            0.0
        } else {
            (1.0 - anim_t) * 16.0
        };
        let sheet_pos = Pos2::new(
            (vp.center().x - modal_w * 0.5).max(vp.left() + 12.0),
            (vp.center().y + slide_y - modal_h * 0.5).max(vp.top() + 12.0),
        );

        let mut toast_msg: Option<String> = None;
        let mut do_go_live = false;
        let mut do_test_stream = false;
        let mut do_save_close = false;
        let mut do_cancel = false;

        egui::Area::new(egui::Id::unique("go_live_preflight_sheet"))
            .order(egui::Order::Foreground)
            .fixed_pos(sheet_pos)
            .interactable(interactive)
            .show(ctx, |ui| {
                ui.multiply_opacity(anim_t);
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .stroke(Stroke::new(1.0, theme::ACCENT))
                    .corner_radius(CornerRadius::same(10))
                    .shadow(egui::Shadow {
                        offset: [0, 14],
                        blur: 32,
                        spread: 2,
                        color: Color32::from_rgba_unmultiplied(0, 0, 0, (160.0 * anim_t) as u8),
                    })
                    .inner_margin(egui::Margin::same(14))
                    .show(ui, |ui| {
                        let inner_w = (modal_w - 28.0).max(280.0);
                        let inner_h = (modal_h - 28.0).max(300.0);
                        ui.set_min_size(egui::vec2(inner_w, inner_h));
                        ui.set_max_size(egui::vec2(inner_w, inner_h));

                        // Header
                        ui.horizontal(|ui| {
                            icons::draw(ui, IconKind::Bolt, 16.0, theme::ACCENT);
                            ui.label(
                                RichText::new("Go Live — Broadcast Info & Check")
                                    .strong()
                                    .size(14.5)
                                    .color(theme::INK),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .add_sized(
                                            egui::vec2(64.0, 26.0),
                                            egui::Button::new("Cancel"),
                                        )
                                        .on_hover_text("Cancel (Esc)")
                                        .clicked()
                                    {
                                        do_cancel = true;
                                    }
                                },
                            );
                        });
                        ui.add_space(4.0);
                        ui.separator();
                        ui.add_space(6.0);

                        let footer_h = 42.0;
                        let scroll_h = (ui.available_height() - footer_h - 8.0).max(160.0);

                        egui::ScrollArea::vertical()
                            .id_salt("go_live_preflight_scroll")
                            .auto_shrink([false, false])
                            .max_height(scroll_h)
                            .show(ui, |ui| {
                                let content_w = (inner_w - 10.0).max(240.0);
                                ui.set_max_width(content_w);

                                // 0. Shared vs Separate Per-Platform Title & Genre Mode
                                if let Some(idx) = widgets::segmented_control(
                                    ui,
                                    "go_live_title_mode_seg",
                                    None,
                                    &["Same Title for All", "Separate per Platform (TW / YT / TT / KK)"],
                                    if self.broadcast_info.same_for_all { 0 } else { 1 },
                                    self.go_live_mode_spring.value,
                                    28.0,
                                    (content_w - 10.0) * 0.5,
                                ) {
                                    self.broadcast_info.same_for_all = idx == 0;
                                    self.go_live_mode_spring
                                        .set_target(idx as f32, self.reduced_motion);
                                }
                                ui.add_space(8.0);

                                if self.broadcast_info.same_for_all {
                                    // 1. Shared Stream Title (Name)
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new("STREAM NAME / TITLE (ALL PLATFORMS)")
                                                .strong()
                                                .size(10.5)
                                                .color(theme::MUTED),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if ui
                                                    .small_button("Copy Title")
                                                    .on_hover_text(
                                                        "Copy stream title to clipboard for Twitch/TikTok/YouTube/Kick",
                                                    )
                                                    .clicked()
                                                {
                                                    match connect::write_clipboard_text(
                                                        self.broadcast_info.title.trim(),
                                                    ) {
                                                        Ok(()) => {
                                                            toast_msg = Some(
                                                                "Copied stream title to clipboard"
                                                                    .to_owned(),
                                                            );
                                                        }
                                                        Err(e) => toast_msg = Some(e),
                                                    }
                                                }
                                                ui.label(
                                                    RichText::new(format!(
                                                        "{}/140",
                                                        self.broadcast_info.title.chars().count()
                                                    ))
                                                    .monospace()
                                                    .size(10.0)
                                                    .color(theme::MUTED),
                                                );
                                            },
                                        );
                                    });
                                    let title_edit = ui.add_sized(
                                        egui::vec2(content_w, 30.0),
                                        egui::TextEdit::singleline(&mut self.broadcast_info.title)
                                            .char_limit(140)
                                            .hint_text("e.g. Ranked Grind — Road to Immortal!"),
                                    );
                                    if self.go_live_just_opened {
                                        title_edit.request_focus();
                                        self.go_live_just_opened = false;
                                    }

                                    ui.add_space(8.0);

                                    // 2. Shared Game / Category / Genre
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new("GAME / GENRE / CATEGORY")
                                                .strong()
                                                .size(10.5)
                                                .color(theme::MUTED),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if ui.small_button("Copy Genre").clicked() {
                                                    match connect::write_clipboard_text(
                                                        self.broadcast_info.category.trim(),
                                                    ) {
                                                        Ok(()) => {
                                                            toast_msg = Some(
                                                                "Copied game/genre to clipboard"
                                                                    .to_owned(),
                                                            );
                                                        }
                                                        Err(e) => toast_msg = Some(e),
                                                    }
                                                }
                                            },
                                        );
                                    });
                                    ui.add_sized(
                                        egui::vec2(content_w, 28.0),
                                        egui::TextEdit::singleline(&mut self.broadcast_info.category)
                                            .hint_text("e.g. Valorant, Bloodborne, Just Chatting..."),
                                    );
                                    ui.add_space(4.0);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                                        for &genre in connect::QUICK_GENRES {
                                            let active = self
                                                .broadcast_info
                                                .category
                                                .eq_ignore_ascii_case(genre);
                                            if widgets::filter_pill(ui, genre, active, theme::ACCENT)
                                                .clicked()
                                            {
                                                self.broadcast_info.category = genre.to_owned();
                                            }
                                        }
                                    });
                                } else {
                                    self.go_live_just_opened = false;
                                    // Separate per-platform Title & Game/Genre cards for Twitch, YouTube, TikTok & Kick
                                    for (plat, label, col, title_slot, cat_slot) in [
                                        (
                                            ChatPlatform::Twitch,
                                            "Twitch",
                                            theme::TWITCH,
                                            &mut self.broadcast_info.twitch_title,
                                            &mut self.broadcast_info.twitch_category,
                                        ),
                                        (
                                            ChatPlatform::YouTube,
                                            "YouTube",
                                            theme::YOUTUBE,
                                            &mut self.broadcast_info.youtube_title,
                                            &mut self.broadcast_info.youtube_category,
                                        ),
                                        (
                                            ChatPlatform::TikTok,
                                            "TikTok",
                                            theme::TIKTOK,
                                            &mut self.broadcast_info.tiktok_title,
                                            &mut self.broadcast_info.tiktok_category,
                                        ),
                                        (
                                            ChatPlatform::Kick,
                                            "Kick",
                                            theme::KICK,
                                            &mut self.broadcast_info.kick_title,
                                            &mut self.broadcast_info.kick_category,
                                        ),
                                    ] {
                                        egui::Frame::new()
                                            .fill(theme::ELEVATED)
                                            .stroke(Stroke::new(1.0, col))
                                            .corner_radius(CornerRadius::same(6))
                                            .inner_margin(egui::Margin::symmetric(8, 6))
                                            .show(ui, |ui| {
                                                ui.horizontal(|ui| {
                                                    icons::draw_chat_platform_logo(ui, plat, 15.0);
                                                    ui.label(
                                                        RichText::new(label)
                                                            .strong()
                                                            .size(11.5)
                                                            .color(theme::INK),
                                                    );
                                                    ui.add_sized(
                                                        egui::vec2(
                                                            (content_w - 235.0).max(140.0),
                                                            24.0,
                                                        ),
                                                        egui::TextEdit::singleline(title_slot)
                                                            .char_limit(140)
                                                            .hint_text(format!(
                                                                "{label} title (blank = default)"
                                                            )),
                                                    );
                                                    ui.add_sized(
                                                        egui::vec2(120.0, 24.0),
                                                        egui::TextEdit::singleline(cat_slot)
                                                            .hint_text("Game / Genre"),
                                                    );
                                                });
                                            });
                                        ui.add_space(4.0);
                                    }
                                }

                                // Twitch Auto-Sync Bar (uses Twitch Helix PATCH /helix/channels!)
                                ui.add_space(6.0);
                                let has_tw_auth = !self.twitch_oauth_draft.trim().is_empty();
                                egui::Frame::new()
                                    .fill(Color32::from_rgba_unmultiplied(145, 70, 255, 22))
                                    .stroke(Stroke::new(1.0, theme::TWITCH))
                                    .corner_radius(CornerRadius::same(6))
                                    .inner_margin(egui::Margin::symmetric(8, 6))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            icons::draw_chat_platform_logo(
                                                ui,
                                                ChatPlatform::Twitch,
                                                16.0,
                                            );
                                            ui.label(
                                                RichText::new("Twitch Title & Game Auto-Update:")
                                                    .strong()
                                                    .size(11.5)
                                                    .color(theme::INK),
                                            );
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if has_tw_auth
                                                        && ui
                                                            .add(
                                                                egui::Button::new(
                                                                    RichText::new("Push to Twitch")
                                                                        .strong()
                                                                        .size(11.0)
                                                                        .color(Color32::WHITE),
                                                                )
                                                                .fill(theme::TWITCH),
                                                            )
                                                            .clicked()
                                                    {
                                                        self.trigger_twitch_broadcast_sync();
                                                    }
                                                    if ui
                                                        .small_button("Paste Token")
                                                        .on_hover_text(
                                                            "Paste Twitch token from clipboard & push title/game to Twitch",
                                                        )
                                                        .clicked()
                                                    {
                                                        if let Some(tok) =
                                                            connect::read_clipboard_text()
                                                                .and_then(|s| {
                                                                    connect::normalize_twitch_oauth_token(
                                                                        &s,
                                                                    )
                                                                })
                                                        {
                                                            self.twitch_oauth_draft = tok;
                                                            self.auto_connect_chat = true;
                                                            let _ = self.save_studio_config();
                                                            self.trigger_twitch_broadcast_sync();
                                                            self.auto_connect_chat_for_platform(
                                                                StreamPlatform::Twitch,
                                                            );
                                                        } else {
                                                            toast_msg = Some(
                                                                "Clipboard empty — click Get Twitch Auth first"
                                                                    .to_owned(),
                                                            );
                                                        }
                                                    }
                                                    let auth_busy =
                                                        self.is_twitch_oauth_flow_active();
                                                    if ui
                                                        .add_enabled(
                                                            !auth_busy,
                                                            egui::Button::new(if auth_busy {
                                                                "Waiting in browser..."
                                                            } else {
                                                                "Get Twitch Auth"
                                                            })
                                                            .small(),
                                                        )
                                                        .on_hover_text(
                                                            "Opens fresh 1-click VantaCast Twitch Auth (Title/Game sync + Follow alerts + Chat) — click Authorize and VantaCast connects automatically",
                                                        )
                                                        .clicked()
                                                    {
                                                        self.start_twitch_oauth_flow();
                                                    }
                                                },
                                            );
                                        });
                                        if let Some(st) = &self.twitch_sync_status {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(st)
                                                        .size(10.5)
                                                        .color(theme::MUTED),
                                                )
                                                .wrap(),
                                            );
                                        }
                                    });

                                ui.add_space(8.0);

                                // 3. Tags, Language & Mature flag
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Tags").size(11.5).color(theme::MUTED),
                                    );
                                    ui.add_sized(
                                        egui::vec2((content_w - 235.0).max(120.0), 26.0),
                                        egui::TextEdit::singleline(&mut self.broadcast_info.tags)
                                            .hint_text("English, Competitive, Ranked"),
                                    );
                                    egui::ComboBox::from_id_salt("go_live_lang_combo")
                                        .width(90.0)
                                        .selected_text(&self.broadcast_info.language)
                                        .show_ui(ui, |ui| {
                                            for lang in [
                                                "English",
                                                "Spanish",
                                                "French",
                                                "German",
                                                "Portuguese",
                                                "Arabic",
                                                "Japanese",
                                                "Other",
                                            ] {
                                                ui.selectable_value(
                                                    &mut self.broadcast_info.language,
                                                    lang.to_owned(),
                                                    lang,
                                                );
                                            }
                                        });
                                    ui.checkbox(&mut self.broadcast_info.mature_content, "18+");
                                });

                                ui.add_space(10.0);
                                ui.separator();
                                ui.add_space(6.0);

                                // 4. Per-Platform Destinations (Twitch / TikTok / YouTube / Kick)
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("PLATFORMS & SYNC DASHBOARDS")
                                            .strong()
                                            .size(10.5)
                                            .color(theme::MUTED),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                RichText::new(
                                                    "Edit Info copies your title & opens that platform's live dashboard",
                                                )
                                                .size(10.0)
                                                .color(theme::MUTED),
                                            );
                                        },
                                    );
                                });
                                ui.add_space(4.0);

                                for target in &mut self.stream_targets {
                                    let has_key = !target.stream_key.trim().is_empty();
                                    let plat_col = stream_platform_color(target.platform);
                                    egui::Frame::new()
                                        .fill(theme::ELEVATED)
                                        .stroke(Stroke::new(
                                            1.0,
                                            if target.enabled && has_key {
                                                plat_col
                                            } else if target.enabled {
                                                theme::WARN
                                            } else {
                                                theme::LINE
                                            },
                                        ))
                                        .corner_radius(CornerRadius::same(6))
                                        .inner_margin(egui::Margin::symmetric(8, 6))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.add(egui::Checkbox::without_text(
                                                    &mut target.enabled,
                                                ));
                                                icons::draw_stream_platform_logo(
                                                    ui,
                                                    target.platform,
                                                    17.0,
                                                );
                                                ui.label(
                                                    RichText::new(&target.name)
                                                        .strong()
                                                        .size(12.0)
                                                        .color(theme::INK),
                                                );

                                                // Quick 16:9 / 9:16 screen selector right in Go Live
                                                let canvas_lbl = target.canvas.short_label();
                                                let canvas_col =
                                                    if target.canvas == CanvasTarget::Vertical {
                                                        theme::TIKTOK
                                                    } else {
                                                        theme::TWITCH
                                                    };
                                                if widgets::filter_pill(
                                                    ui,
                                                    canvas_lbl,
                                                    true,
                                                    canvas_col,
                                                )
                                                .on_hover_text(
                                                    "Click to toggle between 16:9 Landscape and 9:16 Vertical screen",
                                                )
                                                .clicked()
                                                {
                                                    target.canvas =
                                                        if target.canvas == CanvasTarget::Landscape
                                                        {
                                                            CanvasTarget::Vertical
                                                        } else {
                                                            CanvasTarget::Landscape
                                                        };
                                                }

                                                if has_key {
                                                    ui.label(
                                                        RichText::new("KEY READY")
                                                            .monospace()
                                                            .strong()
                                                            .size(9.5)
                                                            .color(theme::OK),
                                                    );
                                                } else if target.enabled {
                                                    ui.label(
                                                        RichText::new("NEEDS KEY")
                                                            .monospace()
                                                            .strong()
                                                            .size(9.5)
                                                            .color(theme::WARN),
                                                    );
                                                }

                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        if let Some(mgr_url) =
                                                            connect::platform_stream_manager_url(
                                                                target.platform,
                                                            )
                                                            && ui
                                                                .small_button("Edit Info")
                                                                .on_hover_text(format!(
                                                                    "Copy your Title & open {} dashboard to verify title/genre",
                                                                    target.name
                                                                ))
                                                                .clicked()
                                                        {
                                                            let _ = connect::write_clipboard_text(
                                                                self.broadcast_info
                                                                    .title_for(target.platform),
                                                            );
                                                            match connect::open_url_in_browser(
                                                                mgr_url,
                                                            ) {
                                                                Ok(()) => {
                                                                    toast_msg = Some(format!(
                                                                        "Copied title & opened {} dashboard",
                                                                        target.name
                                                                    ));
                                                                }
                                                                Err(e) => toast_msg = Some(e),
                                                            }
                                                        }
                                                        if !has_key {
                                                            if ui
                                                                .small_button("Paste Key")
                                                                .clicked()
                                                            {
                                                                if let Some(k) =
                                                                    connect::read_clipboard_text()
                                                                {
                                                                    target.stream_key = k;
                                                                    target.enabled = true;
                                                                    toast_msg = Some(format!(
                                                                        "Pasted {} stream key",
                                                                        target.name
                                                                    ));
                                                                } else {
                                                                    toast_msg = Some(
                                                                        "Clipboard is empty"
                                                                            .to_owned(),
                                                                    );
                                                                }
                                                            }
                                                            if let Some(key_url) =
                                                                connect::platform_stream_key_url(
                                                                    target.platform,
                                                                )
                                                                && ui
                                                                    .small_button("Get Key")
                                                                    .clicked()
                                                            {
                                                                let _ = connect::open_url_in_browser(
                                                                    key_url,
                                                                );
                                                            }
                                                        }
                                                    },
                                                );
                                            });
                                        });
                                    ui.add_space(4.0);
                                }

                                ui.add_space(6.0);

                                // 5. Pre-Flight Technical & Mic Check Strip
                                let mut any_mic_muted = false;
                                for t in &self.audio_tracks {
                                    if t.kind == AudioDeviceKind::InputMic && t.muted {
                                        any_mic_muted = true;
                                    }
                                }
                                let enabled_land = self
                                    .stream_targets
                                    .iter()
                                    .any(|t| t.enabled && t.canvas == CanvasTarget::Landscape);
                                let enabled_vert = self
                                    .stream_targets
                                    .iter()
                                    .any(|t| t.enabled && t.canvas == CanvasTarget::Vertical);
                                let ldim = self.landscape_res.dimensions();
                                let vdim = self.vertical_res.dimensions();
                                let delay_str = if self.stream_delay_secs == 0 {
                                    "Delay: Off".to_owned()
                                } else {
                                    let mb = (self.stream_delay_secs as f32
                                        * (self.stream_bitrate_kbps as f32 / 8.0))
                                        / 1024.0;
                                    format!("Delay: {}s (~{:.0} MB RAM)", self.stream_delay_secs, mb.max(1.0))
                                };
                                let out_summary = match (enabled_land, enabled_vert) {
                                    (true, true) => format!(
                                        "Dual Output: 16:9 {}x{} + 9:16 {}x{} @ {}fps · {} kbps · {}",
                                        ldim[0],
                                        ldim[1],
                                        vdim[0],
                                        vdim[1],
                                        self.output_fps,
                                        self.stream_bitrate_kbps,
                                        delay_str
                                    ),
                                    (false, true) => format!(
                                        "Vertical Output: 9:16 {}x{} @ {}fps · {} kbps · {}",
                                        vdim[0], vdim[1], self.output_fps, self.stream_bitrate_kbps, delay_str
                                    ),
                                    _ => format!(
                                        "Landscape Output: 16:9 {}x{} @ {}fps · {} kbps · {}",
                                        ldim[0], ldim[1], self.output_fps, self.stream_bitrate_kbps, delay_str
                                    ),
                                };
                                egui::Frame::new()
                                    .fill(theme::BG_DEEP)
                                    .stroke(Stroke::new(
                                        1.0,
                                        if any_mic_muted {
                                            theme::WARN
                                        } else {
                                            theme::LINE
                                        },
                                    ))
                                    .corner_radius(CornerRadius::same(6))
                                    .inner_margin(egui::Margin::symmetric(10, 7))
                                    .show(ui, |ui| {
                                        ui.label(
                                            RichText::new(out_summary)
                                                .monospace()
                                                .size(10.5)
                                                .color(theme::MUTED),
                                        );
                                        ui.add_space(4.0);
                                        ui.horizontal_wrapped(|ui| {
                                            ui.label(
                                                RichText::new("Stream Res:")
                                                    .size(11.0)
                                                    .color(theme::MUTED),
                                            );
                                            for &(lbl, preset) in &[
                                                ("1920x1080", LandscapeResolution::P1080),
                                                ("1664x936", LandscapeResolution::P936),
                                                ("1600x900", LandscapeResolution::P900),
                                                ("1280x720", LandscapeResolution::P720),
                                                ("2560x1440", LandscapeResolution::P1440),
                                                ("1440x1080", LandscapeResolution::P1440x1080),
                                            ] {
                                                let sel = self.landscape_res == preset;
                                                if ui.selectable_label(sel, lbl).clicked() {
                                                    self.set_landscape_resolution(preset);
                                                }
                                            }
                                            let is_stretched =
                                                self.active_scene_capture_is_stretched();
                                            if ui
                                                .selectable_label(
                                                    is_stretched,
                                                    "Stretch 4:3 to 16:9",
                                                )
                                                .on_hover_text(
                                                    "Stretch 1440x1080 game cleanly across 1920x1080 with no crop or black bars",
                                                )
                                                .clicked()
                                            {
                                                self.set_active_scene_capture_fit(
                                                    if is_stretched {
                                                        LayerFitMode::Cover
                                                    } else {
                                                        LayerFitMode::Stretch
                                                    },
                                                );
                                            }
                                        });
                                        ui.add_space(4.0);
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new("Anti-Snipe Delay:")
                                                    .size(11.0)
                                                    .color(theme::MUTED),
                                            );
                                            for &(lbl, secs) in &[
                                                ("Off", 0u32),
                                                ("15s", 15),
                                                ("30s", 30),
                                                ("60s", 60),
                                                ("120s", 120),
                                            ] {
                                                let sel = self.stream_delay_secs == secs;
                                                if ui.selectable_label(sel, lbl).clicked() {
                                                    self.stream_delay_secs = secs;
                                                    let _ = self.save_studio_config();
                                                }
                                            }
                                        });
                                        if any_mic_muted {
                                            ui.add_space(4.0);
                                            ui.horizontal(|ui| {
                                                ui.label(
                                                    RichText::new(
                                                        "Warning: Your Microphone is currently MUTED.",
                                                    )
                                                    .strong()
                                                    .size(11.5)
                                                    .color(theme::WARN),
                                                );
                                                if ui.small_button("Unmute Mic").clicked() {
                                                    for tr in &mut self.audio_tracks {
                                                        if tr.kind == AudioDeviceKind::InputMic {
                                                            tr.muted = false;
                                                            if let Some(m) = &self.audio_mixer {
                                                                m.set_track_muted(tr.id, false);
                                                            }
                                                        }
                                                    }
                                                    toast_msg =
                                                        Some("Microphone unmuted!".to_owned());
                                                }
                                            });
                                        }
                                    });
                            });

                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(6.0);

                        // Footer action bar
                        let ready_count = self
                            .stream_targets
                            .iter()
                            .filter(|t| t.enabled && !t.stream_key.trim().is_empty())
                            .count();
                        ui.horizontal(|ui| {
                            if ui
                                .add_sized(
                                    egui::vec2(110.0, 30.0),
                                    egui::Button::new("Save Info Only"),
                                )
                                .clicked()
                            {
                                do_save_close = true;
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let go_label = if ready_count > 0 {
                                        format!(
                                            "Confirm & Go Live ({} {})",
                                            ready_count,
                                            if ready_count == 1 {
                                                "Platform"
                                            } else {
                                                "Platforms"
                                            }
                                        )
                                    } else {
                                        "Add Stream Key to Go Live".to_owned()
                                    };
                                    let btn = ui.add_sized(
                                        egui::vec2(196.0, 30.0),
                                        egui::Button::new(
                                            RichText::new(go_label)
                                                .strong()
                                                .color(theme::INK_ON_WHITE),
                                        )
                                        .fill(if ready_count > 0 {
                                            theme::ACCENT
                                        } else {
                                            theme::WARN
                                        }),
                                    );
                                    if btn.clicked() {
                                        do_go_live = true;
                                    }
                                    let test_btn = ui
                                        .add_sized(
                                            egui::vec2(154.0, 30.0),
                                            egui::Button::new(
                                                RichText::new("Test Stream (No VOD)")
                                                    .strong()
                                                    .size(11.5)
                                                    .color(theme::INK),
                                            )
                                            .fill(theme::ELEVATED)
                                            .stroke(Stroke::new(1.0, theme::LINE_STRONG)),
                                        )
                                        .on_hover_text(
                                            "Private benchmark: encodes full stream locally on GPU-Direct NVENC to test FPS & input lag without going public or saving a VOD",
                                        );
                                    if test_btn.clicked() {
                                        do_test_stream = true;
                                    }
                                },
                            );
                        });
                    });
            });

        if let Some(msg) = toast_msg {
            self.toast(msg);
        }
        if do_cancel {
            self.close_go_live_modal();
        } else if do_save_close {
            let _ = self.save_studio_config();
            self.toast("Saved broadcast title, genre & tags");
            self.close_go_live_modal();
        } else if do_test_stream {
            let _ = self.save_studio_config();
            self.close_go_live_modal();
            self.start_test_stream();
        } else if do_go_live {
            let _ = self.save_studio_config();
            let twitch_enabled = self
                .stream_targets
                .iter()
                .any(|t| t.enabled && t.platform == StreamPlatform::Twitch);
            if twitch_enabled && !self.twitch_oauth_draft.trim().is_empty() {
                self.trigger_twitch_broadcast_sync();
            }
            self.close_go_live_modal();
            self.start_stream();
        }
    }

}
