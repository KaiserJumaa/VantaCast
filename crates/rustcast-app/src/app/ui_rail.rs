//! Dedicated Creator Rail: Viewer Interactions / Alerts Feed + Unified Live Chat.
//!
//! Smoothly resizable from 236px to 520px with zero layout resistance or snap-back:
//! never forces `ui.set_width(...)` inside frames so `egui::Panel::right` stays
//! exactly where you drag it.

use super::{FastConnectTab, RustCastApp};
use crate::alerts::ActivityFilter;
use crate::{connect, icons, theme, widgets};
use eframe::egui::{self, Color32, CornerRadius, Pos2, RichText, Stroke};
use rustcast_chat::{
    ActivityKind, ChatBadge, ChatPlatform, PlatformConnectionState, TwitchFollowAlertState,
    UnifiedActivityEvent, UnifiedChatMessage,
};

impl RustCastApp {
    pub(super) fn draw_creator_rail(&mut self, ui: &mut egui::Ui) {
        if !self.show_creator_rail {
            return;
        }

        egui::Panel::right("creator_rail")
            .resizable(true)
            .default_size(296.0)
            .size_range(236.0..=520.0)
            .frame(
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .stroke(Stroke::new(1.0, theme::LINE))
                    .inner_margin(egui::Margin::same(10)),
            )
            .show(ui, |ui| {
                ui.set_clip_rect(ui.max_rect());

                // 1. Dedicated Alerts & Viewer Interactions Feed header (compact so panel shrinks smoothly)
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("ALERTS")
                            .strong()
                            .size(11.0)
                            .color(theme::MUTED),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        if ui
                            .small_button("Test")
                            .on_hover_text(
                                "Trigger a live Follow, Sub, Gift, or Donation alert on stream & preview",
                            )
                            .clicked()
                        {
                            self.trigger_test_viewer_alert();
                        }

                        let sfx_on = self.alert_sound_cfg.enabled;
                        let sfx_resp = widgets::filter_pill(
                            ui,
                            if sfx_on { "Sound" } else { "Muted" },
                            sfx_on || self.show_alert_sound_popover,
                            if sfx_on { theme::OK } else { theme::ACCENT },
                        )
                        .on_hover_text(
                            "Configure alert sound effects (built-in chime or custom .wav/.mp3 per alert, 0% GPU cost)",
                        );
                        if sfx_resp.clicked() {
                            self.alert_sound_popover_anchor =
                                Pos2::new(sfx_resp.rect.left() - 220.0, sfx_resp.rect.bottom() + 6.0);
                            self.show_alert_sound_popover = !self.show_alert_sound_popover;
                        }

                        let alerts_on = self.alert_queue.is_enabled();
                        let toggle_lbl = if alerts_on { "Overlay: On" } else { "Feed Only" };
                        if widgets::filter_pill(ui, toggle_lbl, alerts_on, theme::OK)
                            .on_hover_text(
                                "On-stream alert popups use native hardware VPE (0% browser/CEF, 0% idle GPU). Switch to Feed Only to disable on-stream popups.",
                            )
                            .clicked()
                        {
                            let next = !alerts_on;
                            self.alert_queue.set_enabled(next);
                            if !next {
                                self.clear_active_alert_overlay();
                            }
                            let _ = self.save_studio_config();
                            self.toast(if next {
                                "On-stream alert popups enabled (0% idle GPU)"
                            } else {
                                "Alerts set to Feed Only (on-stream popups off)"
                            });
                        }
                    });
                });

                // Filter tabs: All | Follows | Subs | Gifts
                ui.add_space(3.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                    for &(lbl, filt) in &[
                        ("All", ActivityFilter::All),
                        ("Follows", ActivityFilter::Follows),
                        ("Subs", ActivityFilter::Subs),
                        ("Gifts", ActivityFilter::Gifts),
                    ] {
                        if widgets::filter_pill(ui, lbl, self.activity_filter == filt, theme::ACCENT)
                            .clicked()
                        {
                            self.activity_filter = filt;
                        }
                    }
                    if self.chat_manager.twitch_follow_state() == TwitchFollowAlertState::Ready {
                        ui.label(
                            RichText::new("Follows Live")
                                .size(10.0)
                                .strong()
                                .color(theme::OK),
                        )
                        .on_hover_text(
                            "Twitch EventSub live Follow alerts are active (0% idle CPU/GPU)",
                        );
                    }
                });

                // 1-click helper banner if Twitch is connected without live Follow alert permission
                let tw_follow_state = self.chat_manager.twitch_follow_state();
                if matches!(
                    tw_follow_state,
                    TwitchFollowAlertState::NoToken | TwitchFollowAlertState::MissingScope
                ) {
                    ui.add_space(4.0);
                    egui::Frame::new()
                        .fill(theme::ELEVATED)
                        .stroke(Stroke::new(1.0, theme::LINE_STRONG))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(egui::Margin::symmetric(8, 6))
                        .show(ui, |ui| {
                            let hint = if tw_follow_state == TwitchFollowAlertState::MissingScope {
                                "Refresh Twitch Auth to enable live Follow alerts"
                            } else {
                                "Connect Twitch Auth to get live Follow alerts"
                            };
                            ui.add(
                                egui::Label::new(
                                    RichText::new(hint).size(10.5).color(theme::INK),
                                )
                                .wrap(),
                            );
                            ui.add_space(3.0);
                            let auth_busy = self.is_twitch_oauth_flow_active();
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.0;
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
                                        "Opens fresh 1-click VantaCast Twitch Auth (Follows + Chat + Title) — click Authorize in browser and VantaCast connects automatically",
                                    )
                                    .clicked()
                                {
                                    self.start_twitch_oauth_flow();
                                }
                                if ui.small_button("Paste Token").clicked() {
                                    if let Some(tok) = connect::read_clipboard_text()
                                        .and_then(|s| connect::normalize_twitch_oauth_token(&s))
                                    {
                                        self.twitch_oauth_draft = tok;
                                        self.auto_connect_chat = true;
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
                                            self.toast(
                                                "Twitch Auth saved — live Follow alerts connecting",
                                            );
                                        } else {
                                            self.trigger_twitch_login_resolve();
                                            self.toast(
                                                "Twitch Auth saved — connecting channel and live Follow alerts",
                                            );
                                        }
                                        let _ = self.save_studio_config();
                                    } else {
                                        self.toast(
                                            "Clipboard empty — click Get Twitch Auth first",
                                        );
                                    }
                                }
                            });
                        });
                }
                ui.separator();

                let matching: Vec<&UnifiedActivityEvent> = self
                    .activities
                    .iter()
                    .filter(|ev| self.activity_filter.matches(ev))
                    .take(25)
                    .collect();

                let feed_h = if matching.is_empty() { 70.0 } else { 156.0 };
                egui::ScrollArea::vertical()
                    .id_salt("alerts_activity_scroll")
                    .auto_shrink([false, true])
                    .max_height(feed_h)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 5.0;
                        if matching.is_empty() {
                            egui::Frame::new()
                                .fill(theme::BG_DEEP)
                                .stroke(Stroke::new(1.0, theme::LINE))
                                .corner_radius(CornerRadius::same(6))
                                .inner_margin(egui::Margin::symmetric(10, 9))
                                .show(ui, |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(
                                                "No viewer follows, subs, gifts, or donations yet. Click Test to preview on stream.",
                                            )
                                            .size(11.0)
                                            .color(theme::MUTED),
                                        )
                                        .wrap(),
                                    );
                                });
                        } else {
                            for ev in matching {
                                egui::Frame::new()
                                    .fill(theme::ELEVATED)
                                    .stroke(Stroke::new(1.0, theme::LINE))
                                    .corner_radius(CornerRadius::same(6))
                                    .inner_margin(egui::Margin::symmetric(8, 5))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 5.0;
                                            icons::draw_chat_platform_logo(ui, ev.platform, 14.0);
                                            icons::draw_activity_kind_icon(ui, ev.kind, 14.0);
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&ev.user)
                                                        .strong()
                                                        .size(11.5)
                                                        .color(theme::INK),
                                                )
                                                .truncate(),
                                            );
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    ui.label(
                                                        RichText::new(&ev.age)
                                                            .monospace()
                                                            .size(10.0)
                                                            .color(theme::MUTED),
                                                    );
                                                },
                                            );
                                        });
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&ev.action)
                                                    .size(11.0)
                                                    .color(theme::MUTED),
                                            )
                                            .wrap(),
                                        );
                                    });
                            }
                        }
                    });

                ui.add_space(10.0);

                // 2. Unified Live Chat Header (Twitch + TikTok + YouTube + Kick)
                let state_color = |s: &PlatformConnectionState| match s {
                    PlatformConnectionState::Connected(_) => theme::OK,
                    PlatformConnectionState::Connecting => theme::WARN,
                    PlatformConnectionState::Error(_) => theme::LIVE,
                    PlatformConnectionState::Disconnected => theme::MUTED,
                };
                let tw_col = state_color(&self.chat_manager.twitch_status());
                let tt_col = state_color(&self.chat_manager.tiktok_status());
                let yt_col = state_color(&self.chat_manager.youtube_status());
                let kk_col = state_color(&self.chat_manager.kick_status());

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("CHAT")
                            .strong()
                            .size(11.0)
                            .color(theme::MUTED),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 3.0;
                        let link_btn = ui
                            .small_button("Link")
                            .on_hover_text(
                                "Fast-connect Twitch, TikTok, YouTube, or Kick live chat",
                            );
                        if link_btn.clicked() {
                            self.open_fast_connect(
                                FastConnectTab::QuickChat,
                                Some(Pos2::new(
                                    (link_btn.rect.left() - 360.0).max(16.0),
                                    link_btn.rect.bottom() + 6.0,
                                )),
                            );
                        }
                        icons::draw_chat_platform_logo(ui, ChatPlatform::Kick, 12.5);
                        icons::status_dot(ui, 2.5, kk_col);
                        icons::draw_chat_platform_logo(ui, ChatPlatform::YouTube, 12.5);
                        icons::status_dot(ui, 2.5, yt_col);
                        icons::draw_chat_platform_logo(ui, ChatPlatform::TikTok, 12.5);
                        icons::status_dot(ui, 2.5, tt_col);
                        icons::draw_chat_platform_logo(ui, ChatPlatform::Twitch, 12.5);
                        icons::status_dot(ui, 2.5, tw_col);
                    });
                });

                // Platform filter pills: All | TW | TT | YT | Kick
                ui.add_space(3.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                    if widgets::filter_pill(ui, "All", self.chat_filter.is_none(), theme::ACCENT)
                        .clicked()
                    {
                        self.chat_filter = None;
                    }
                    if widgets::filter_pill(
                        ui,
                        "TW",
                        self.chat_filter == Some(ChatPlatform::Twitch),
                        theme::TWITCH,
                    )
                    .clicked()
                    {
                        self.chat_filter = Some(ChatPlatform::Twitch);
                    }
                    if widgets::filter_pill(
                        ui,
                        "TT",
                        self.chat_filter == Some(ChatPlatform::TikTok),
                        theme::TIKTOK,
                    )
                    .clicked()
                    {
                        self.chat_filter = Some(ChatPlatform::TikTok);
                    }
                    if widgets::filter_pill(
                        ui,
                        "YT",
                        self.chat_filter == Some(ChatPlatform::YouTube),
                        theme::YOUTUBE,
                    )
                    .clicked()
                    {
                        self.chat_filter = Some(ChatPlatform::YouTube);
                    }
                    if widgets::filter_pill(
                        ui,
                        "Kick",
                        self.chat_filter == Some(ChatPlatform::Kick),
                        theme::KICK,
                    )
                    .clicked()
                    {
                        self.chat_filter = Some(ChatPlatform::Kick);
                    }
                });
                ui.separator();

                let input_height = 36.0;
                let scroll_height = (ui.available_height() - input_height - 16.0).max(120.0);

                egui::Frame::new()
                    .fill(theme::BG_DEEP)
                    .stroke(Stroke::new(1.0, theme::LINE))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_min_height(scroll_height);
                        egui::ScrollArea::vertical()
                            .id_salt("live_chat_scroll")
                            .auto_shrink([false, false])
                            .min_scrolled_height(scroll_height)
                            .max_height(scroll_height)
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                for msg in &self.chat_messages {
                                    if let Some(filter) = self.chat_filter
                                        && msg.platform != filter
                                    {
                                        continue;
                                    }
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing.x = 4.0;
                                        icons::draw_chat_platform_logo(ui, msg.platform, 15.0);
                                        for &badge in &msg.badges {
                                            icons::draw_chat_badge_icon(ui, badge, 15.0);
                                        }
                                        let author_col = Color32::from_rgb(
                                            msg.author_rgb[0],
                                            msg.author_rgb[1],
                                            msg.author_rgb[2],
                                        );
                                        ui.label(
                                            RichText::new(format!("{}:", msg.author))
                                                .strong()
                                                .size(12.0)
                                                .color(author_col),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&msg.body)
                                                    .size(12.0)
                                                    .color(theme::INK),
                                            )
                                            .wrap(),
                                        );
                                    });
                                    ui.add_space(4.0);
                                }
                            });
                    });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let hint = if self.chat_manager.can_send_twitch() {
                        "Send to Twitch chat..."
                    } else {
                        "Send local preview message..."
                    };
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.chat_draft)
                            .hint_text(hint)
                            .desired_width((ui.available_width() - 62.0).max(60.0)),
                    );
                    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if (ui.button("Send").clicked() || enter) && !self.chat_draft.trim().is_empty()
                    {
                        let body = self.chat_draft.trim().to_owned();
                        if self.chat_manager.can_send_twitch() {
                            if let Err(err) = self.chat_manager.send_twitch_message(&body) {
                                self.toast(err.to_string());
                            } else {
                                self.push_chat_message(UnifiedChatMessage {
                                    platform: ChatPlatform::Twitch,
                                    author: if self.twitch_username_draft.trim().is_empty() {
                                        "You".to_owned()
                                    } else {
                                        self.twitch_username_draft.trim().to_owned()
                                    },
                                    author_rgb: [16, 185, 129],
                                    badges: vec![ChatBadge::Broadcaster],
                                    body,
                                    emotes: Vec::new(),
                                });
                            }
                        } else {
                            self.push_chat_message(UnifiedChatMessage {
                                platform: ChatPlatform::System,
                                author: "You".to_owned(),
                                author_rgb: [16, 185, 129],
                                badges: Vec::new(),
                                body,
                                emotes: Vec::new(),
                            });
                        }
                        self.chat_draft.clear();
                    }
                });
            });
    }

    fn trigger_test_viewer_alert(&mut self) {
        let samples = [
            UnifiedActivityEvent {
                platform: ChatPlatform::Twitch,
                kind: ActivityKind::Follow,
                user: "ValoClutch".to_owned(),
                action: "just followed the channel".to_owned(),
                age: "now".to_owned(),
            },
            UnifiedActivityEvent {
                platform: ChatPlatform::Twitch,
                kind: ActivityKind::GiftSub,
                user: "AceSniper".to_owned(),
                action: "gifted 5 Tier 1 Subs".to_owned(),
                age: "now".to_owned(),
            },
            UnifiedActivityEvent {
                platform: ChatPlatform::TikTok,
                kind: ActivityKind::TikTokGift,
                user: "kaiser_fan".to_owned(),
                action: "sent 10x Galaxy".to_owned(),
                age: "now".to_owned(),
            },
            UnifiedActivityEvent {
                platform: ChatPlatform::YouTube,
                kind: ActivityKind::Bits,
                user: "RadiantGG".to_owned(),
                action: "donated $10.00 Super Chat".to_owned(),
                age: "now".to_owned(),
            },
            UnifiedActivityEvent {
                platform: ChatPlatform::Twitch,
                kind: ActivityKind::Raid,
                user: "NightShift".to_owned(),
                action: "raided with 42 viewers".to_owned(),
                age: "now".to_owned(),
            },
        ];
        let ev = samples[self.test_alert_cycle % samples.len()].clone();
        self.test_alert_cycle = self.test_alert_cycle.wrapping_add(1);
        self.push_activity(ev);
    }
}
