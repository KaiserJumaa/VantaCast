//! Studio Settings modal (Multi-Stream destinations, Unified Live Chat, Hotkeys & Storage)
//! and TikFinity relay performance confirmation dialog.

use super::{RustCastApp, SettingsTab, stream_platform_color};
use crate::config::StudioConfig;
use crate::connect;
use crate::hotkeys::HOTKEY_BINDINGS;
use crate::icons;
use crate::theme;
use crate::updater::{RELEASES_PAGE_URL, UpdateState};
use crate::widgets;
use eframe::egui::{self, CornerRadius, RichText, Stroke};
use rustcast_chat::{
    ChatBadge, ChatPlatform, DEFAULT_TIKFINITY_WS_URL, PlatformConnectionState, UnifiedChatMessage,
};
use rustcast_core::CanvasTarget;
use rustcast_output::{StreamPlatform, StreamTarget};

impl RustCastApp {
    pub(super) fn draw_settings_modal(&mut self, ctx: &egui::Context) {
        if !self.show_settings_modal {
            return;
        }

        let mut open = self.show_settings_modal;
        if !self.show_tikfinity_confirm_modal
            && ctx.input(|i| i.key_pressed(egui::Key::Escape))
        {
            self.show_settings_modal = false;
            return;
        }
        let mut toast_msg: Option<String> = None;

        egui::Window::new("VantaCast Studio Settings")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(580.0)
            .default_height(480.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if widgets::filter_pill(
                        ui,
                        "Multi-Stream (RTMP)",
                        self.settings_tab == SettingsTab::MultiStream,
                        theme::ACCENT,
                    )
                    .clicked()
                    {
                        self.settings_tab = SettingsTab::MultiStream;
                    }
                    if widgets::filter_pill(
                        ui,
                        "Unified Live Chat",
                        self.settings_tab == SettingsTab::LiveChat,
                        theme::TWITCH,
                    )
                    .clicked()
                    {
                        self.settings_tab = SettingsTab::LiveChat;
                    }
                    if widgets::filter_pill(
                        ui,
                        "Hotkeys & Updates",
                        self.settings_tab == SettingsTab::HotkeysStorage,
                        theme::OK,
                    )
                    .clicked()
                    {
                        self.settings_tab = SettingsTab::HotkeysStorage;
                    }
                });
                ui.separator();

                match self.settings_tab {
                    SettingsTab::MultiStream => {
                        ui.label(
                            RichText::new(format!(
                                "Dual-Canvas Multi-Stream on {}: platforms on the same canvas share 1 hardware encode (e.g. Twitch/YT/Kick on 16:9 + TikTok on separate 9:16).",
                                self.hw_encoder_name
                            ))
                            .size(12.0)
                            .color(theme::MUTED),
                        );
                        ui.add_space(6.0);

                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Video Bitrate:").size(12.0).color(theme::INK));
                            for &(kbps, label) in &[
                                (3500, "3500 kbps"),
                                (6000, "6000 kbps (1080p60)"),
                                (8000, "8000 kbps"),
                            ] {
                                if widgets::filter_pill(
                                    ui,
                                    label,
                                    self.stream_bitrate_kbps == kbps,
                                    theme::ACCENT,
                                )
                                .clicked()
                                {
                                    self.stream_bitrate_kbps = kbps;
                                }
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.checkbox(&mut self.show_stream_keys, "Show Keys");
                            });
                        });
                        ui.add_space(6.0);

                        let is_live = self.is_streaming();
                        let mut remove_idx: Option<usize> = None;

                        egui::ScrollArea::vertical()
                            .id_salt("stream_targets_scroll")
                            .max_height(310.0)
                            .show(ui, |ui| {
                                for (idx, target) in self.stream_targets.iter_mut().enumerate() {
                                    egui::Frame::new()
                                        .fill(theme::ELEVATED)
                                        .stroke(Stroke::new(
                                            1.0,
                                            if target.enabled {
                                                stream_platform_color(target.platform)
                                            } else {
                                                theme::LINE
                                            },
                                        ))
                                        .corner_radius(CornerRadius::same(6))
                                        .inner_margin(egui::Margin::same(8))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.add_enabled(
                                                    !is_live,
                                                    egui::Checkbox::without_text(&mut target.enabled),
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
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        if idx >= 4
                                                            && !is_live
                                                            && ui.small_button("Remove").clicked()
                                                        {
                                                            remove_idx = Some(idx);
                                                        }
                                                        ui.add_enabled_ui(!is_live, |ui| {
                                                            if widgets::filter_pill(
                                                                ui,
                                                                "9:16",
                                                                target.canvas
                                                                    == CanvasTarget::Vertical,
                                                                theme::TIKTOK,
                                                            )
                                                            .on_hover_text(
                                                                "Send the Vertical 9:16 TikTok screen to this platform",
                                                            )
                                                            .clicked()
                                                            {
                                                                target.canvas =
                                                                    CanvasTarget::Vertical;
                                                            }
                                                            if widgets::filter_pill(
                                                                ui,
                                                                "16:9",
                                                                target.canvas
                                                                    == CanvasTarget::Landscape,
                                                                theme::TWITCH,
                                                            )
                                                            .on_hover_text(
                                                                "Send the Landscape 16:9 Twitch screen to this platform",
                                                            )
                                                            .clicked()
                                                            {
                                                                target.canvas =
                                                                    CanvasTarget::Landscape;
                                                            }
                                                        });
                                                    },
                                                );
                                            });
                                            ui.add_space(4.0);
                                            ui.horizontal(|ui| {
                                                ui.label(
                                                    RichText::new("Server")
                                                        .monospace()
                                                        .size(11.0)
                                                        .color(theme::MUTED),
                                                );
                                                ui.add_enabled(
                                                    !is_live,
                                                    egui::TextEdit::singleline(&mut target.ingest_url)
                                                        .desired_width(ui.available_width()),
                                                );
                                            });
                                            ui.horizontal(|ui| {
                                                ui.label(
                                                    RichText::new("Key   ")
                                                        .monospace()
                                                        .size(11.0)
                                                        .color(theme::MUTED),
                                                );
                                                let has_dash =
                                                    connect::platform_stream_key_url(target.platform)
                                                        .is_some();
                                                let btn_reserve = if has_dash { 150.0 } else { 62.0 };
                                                ui.add_enabled(
                                                    !is_live,
                                                    egui::TextEdit::singleline(&mut target.stream_key)
                                                        .password(!self.show_stream_keys)
                                                        .hint_text("Paste platform stream key...")
                                                        .desired_width(
                                                            (ui.available_width() - btn_reserve)
                                                                .max(120.0),
                                                        ),
                                                );
                                                if ui
                                                    .add_enabled(
                                                        !is_live,
                                                        egui::Button::new("Paste"),
                                                    )
                                                    .on_hover_text(
                                                        "Paste stream key from clipboard and enable platform",
                                                    )
                                                    .clicked()
                                                {
                                                    if let Some(clip) = connect::read_clipboard_text()
                                                    {
                                                        target.stream_key = clip;
                                                        target.enabled = true;
                                                        toast_msg = Some(format!(
                                                            "Pasted {} stream key & enabled",
                                                            target.name
                                                        ));
                                                    } else {
                                                        toast_msg = Some(
                                                            "Clipboard is empty — copy your key first"
                                                                .to_owned(),
                                                        );
                                                    }
                                                }
                                                if let Some(url) =
                                                    connect::platform_stream_key_url(target.platform)
                                                    && ui
                                                        .button("Get Key")
                                                        .on_hover_text(format!(
                                                            "Open {} Stream Key settings in your browser",
                                                            target.name
                                                        ))
                                                        .clicked()
                                                {
                                                    match connect::open_url_in_browser(url) {
                                                        Ok(()) => {
                                                            toast_msg = Some(format!(
                                                                "Opened {} stream settings — copy key & click Paste",
                                                                target.name
                                                            ));
                                                        }
                                                        Err(e) => toast_msg = Some(e),
                                                    }
                                                }
                                            });
                                        });
                                    ui.add_space(5.0);
                                }
                            });

                        if let Some(idx) = remove_idx {
                            self.stream_targets.remove(idx);
                        }

                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(!is_live, egui::Button::new("+ Add Custom RTMP"))
                                .clicked()
                            {
                                let id = self.next_target_id;
                                self.next_target_id += 1;
                                self.stream_targets.push(StreamTarget {
                                    id,
                                    platform: StreamPlatform::Custom,
                                    name: format!("Custom RTMP {}", id - 9),
                                    ingest_url: StreamPlatform::Custom
                                        .default_ingest_url()
                                        .to_owned(),
                                    stream_key: String::new(),
                                    enabled: true,
                                    canvas: CanvasTarget::Landscape,
                                });
                            }
                            ui.label(
                                RichText::new(
                                    "Pick 16:9 or 9:16 per platform to send separate Twitch & TikTok screens.",
                                )
                                .size(11.0)
                                .color(theme::MUTED),
                            );
                        });
                    }
                    SettingsTab::LiveChat => {
                        egui::ScrollArea::vertical()
                            .id_salt("live_chat_settings_scroll")
                            .max_height(400.0)
                            .show(ui, |ui| {
                        // 1. Twitch IRC Card
                        let tw_status = self.chat_manager.twitch_status();
                        let tw_connected = !matches!(tw_status, PlatformConnectionState::Disconnected);
                        egui::Frame::new()
                            .fill(theme::ELEVATED)
                            .stroke(Stroke::new(1.0, theme::TWITCH))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    icons::draw_chat_platform_logo(ui, ChatPlatform::Twitch, 18.0);
                                    ui.label(
                                        RichText::new("Twitch Live Chat (Zero-Login Read-Only or OAuth)")
                                            .strong()
                                            .size(12.5)
                                            .color(theme::INK),
                                    );
                                });
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new("Channel:").size(12.0).color(theme::MUTED));
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.twitch_channel_draft)
                                            .hint_text("e.g. shroud or twitch.tv/yourname")
                                            .desired_width(220.0),
                                    );
                                    if tw_connected {
                                        if ui.button("Disconnect").clicked() {
                                            self.chat_manager.disconnect_twitch();
                                            toast_msg = Some("Disconnected Twitch chat".to_owned());
                                        }
                                    } else if ui.button("Connect Twitch").clicked() {
                                        match self.chat_manager.connect_twitch(
                                            &self.twitch_channel_draft,
                                            Some(&self.twitch_username_draft),
                                            Some(&self.twitch_oauth_draft),
                                        ) {
                                            Ok(()) => {
                                                toast_msg = Some("Connecting to Twitch chat...".to_owned());
                                            }
                                            Err(err) => {
                                                toast_msg = Some(err.to_string());
                                            }
                                        }
                                    }
                                });
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Optional Reply:")
                                            .size(11.0)
                                            .color(theme::MUTED),
                                    );
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.twitch_username_draft)
                                            .hint_text("Twitch user")
                                            .desired_width(105.0),
                                    );
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.twitch_oauth_draft)
                                            .password(true)
                                            .hint_text("oauth:token (optional)")
                                            .desired_width(135.0),
                                    );
                                    if ui
                                        .small_button("Paste")
                                        .on_hover_text(
                                            "Paste Twitch Access Token from clipboard (saved encrypted to your Windows account)",
                                        )
                                        .clicked()
                                    {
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
                                            } else {
                                                self.trigger_twitch_login_resolve();
                                            }
                                            let _ = self.save_studio_config();
                                            toast_msg = Some(
                                                "Saved Twitch Auth securely to your PC & connected live chat + Follow alerts"
                                                    .to_owned(),
                                            );
                                        } else {
                                            toast_msg =
                                                Some("Clipboard is empty".to_owned());
                                        }
                                    }
                                    if ui
                                        .small_button("Get Auth")
                                        .on_hover_text(
                                            "Opens pre-configured VantaCast Twitch Auth (Follow alerts + Chat + Title sync) — authorize, copy Access Token, then click Paste",
                                        )
                                        .clicked()
                                    {
                                        match connect::open_url_in_browser(
                                            connect::TWITCH_CHAT_OAUTH_URL,
                                        ) {
                                            Ok(()) => {
                                                toast_msg = Some(
                                                    "Opened VantaCast Twitch Auth (scopes pre-selected) — copy Access Token & click Paste"
                                                        .to_owned(),
                                                );
                                            }
                                            Err(e) => toast_msg = Some(e),
                                        }
                                    }
                                });
                                let vault_note = if !self.twitch_oauth_draft.trim().is_empty() {
                                    "  |  Auth saved locally (Windows encrypted)"
                                } else {
                                    ""
                                };
                                ui.label(
                                    RichText::new(format!("Status: {:?}{}", tw_status, vault_note))
                                        .monospace()
                                        .size(10.5)
                                        .color(theme::MUTED),
                                );
                            });

                        ui.add_space(7.0);

                        // 2. YouTube Live Chat Card (Zero-Login InnerTube)
                        let yt_status = self.chat_manager.youtube_status();
                        let yt_connected = !matches!(yt_status, PlatformConnectionState::Disconnected);
                        egui::Frame::new()
                            .fill(theme::ELEVATED)
                            .stroke(Stroke::new(1.0, theme::YOUTUBE))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    icons::draw_chat_platform_logo(ui, ChatPlatform::YouTube, 18.0);
                                    ui.label(
                                        RichText::new("YouTube Live Chat (Zero-Login)")
                                            .strong()
                                            .size(12.5)
                                            .color(theme::INK),
                                    );
                                });
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new("Channel / URL:").size(12.0).color(theme::MUTED));
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.youtube_channel_draft)
                                            .hint_text("@LofiGirl or youtube.com/watch?v=...")
                                            .desired_width(230.0),
                                    );
                                    if yt_connected {
                                        if ui.button("Disconnect").clicked() {
                                            self.chat_manager.disconnect_youtube();
                                            toast_msg = Some("Disconnected YouTube chat".to_owned());
                                        }
                                    } else if ui.button("Connect YouTube").clicked() {
                                        match self.chat_manager.connect_youtube(&self.youtube_channel_draft) {
                                            Ok(()) => {
                                                toast_msg = Some("Connecting to YouTube live chat...".to_owned());
                                            }
                                            Err(err) => {
                                                toast_msg = Some(err.to_string());
                                            }
                                        }
                                    }
                                });
                                ui.label(
                                    RichText::new(format!("Status: {:?}", yt_status))
                                        .monospace()
                                        .size(10.5)
                                        .color(theme::MUTED),
                                );
                            });

                        ui.add_space(7.0);

                        // 3. Kick Live Chat Card (Zero-Login)
                        let kk_status = self.chat_manager.kick_status();
                        let kk_connected = !matches!(kk_status, PlatformConnectionState::Disconnected);
                        egui::Frame::new()
                            .fill(theme::ELEVATED)
                            .stroke(Stroke::new(1.0, theme::KICK))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    icons::draw_chat_platform_logo(ui, ChatPlatform::Kick, 18.0);
                                    ui.label(
                                        RichText::new("Kick Live Chat (Zero-Login)")
                                            .strong()
                                            .size(12.5)
                                            .color(theme::INK),
                                    );
                                });
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new("Channel:").size(12.0).color(theme::MUTED));
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.kick_channel_draft)
                                            .hint_text("e.g. xqc or kick.com/yourname")
                                            .desired_width(230.0),
                                    );
                                    if kk_connected {
                                        if ui.button("Disconnect").clicked() {
                                            self.chat_manager.disconnect_kick();
                                            toast_msg = Some("Disconnected Kick chat".to_owned());
                                        }
                                    } else if ui.button("Connect Kick").clicked() {
                                        match self.chat_manager.connect_kick(&self.kick_channel_draft) {
                                            Ok(()) => {
                                                toast_msg = Some("Connecting to Kick live chat...".to_owned());
                                            }
                                            Err(err) => {
                                                toast_msg = Some(err.to_string());
                                            }
                                        }
                                    }
                                });
                                ui.label(
                                    RichText::new(format!("Status: {:?}", kk_status))
                                        .monospace()
                                        .size(10.5)
                                        .color(theme::MUTED),
                                );
                            });

                        ui.add_space(7.0);

                        // 4. TikTok Live Card — Clean 1-Click TikFinity Connect (Warning shown in popup modal!)
                        let tt_status = self.chat_manager.tiktok_status();
                        let tt_connected = !matches!(tt_status, PlatformConnectionState::Disconnected);
                        egui::Frame::new()
                            .fill(theme::ELEVATED)
                            .stroke(Stroke::new(1.0, theme::TIKTOK))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    icons::draw_chat_platform_logo(ui, ChatPlatform::TikTok, 18.0);
                                    ui.label(
                                        RichText::new("TikTok Live Chat (1-Click TikFinity Relay)")
                                            .strong()
                                            .size(12.5)
                                            .color(theme::INK),
                                    );
                                });
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Relay:")
                                            .size(11.5)
                                            .color(theme::MUTED),
                                    );
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.tiktok_bridge_draft)
                                            .hint_text("ws://127.0.0.1:21213/")
                                            .desired_width(210.0),
                                    );
                                    if tt_connected {
                                        if ui.button("Disconnect").clicked() {
                                            self.chat_manager.disconnect_tiktok();
                                            toast_msg = Some("Disconnected TikTok relay".to_owned());
                                        }
                                    } else if ui.button("1-Click Connect TikTok").clicked() {
                                        self.show_tikfinity_confirm_modal = true;
                                    }
                                });
                                ui.label(
                                    RichText::new(format!("Status: {:?}", tt_status))
                                        .monospace()
                                        .size(10.5)
                                        .color(theme::MUTED),
                                );
                            });

                        ui.add_space(6.0);
                        ui.checkbox(
                            &mut self.auto_connect_chat,
                            "Auto-connect saved Twitch / YouTube / Kick chat when app launches",
                        );

                        ui.add_space(6.0);
                        if ui
                            .button("Preview Merged 4-Platform Chat & Badges")
                            .clicked()
                        {
                            self.push_chat_message(UnifiedChatMessage {
                                platform: ChatPlatform::Twitch,
                                author: "NightMod".to_owned(),
                                author_rgb: [169, 112, 255],
                                badges: vec![ChatBadge::Moderator, ChatBadge::Subscriber],
                                body: "Twitch chat with Glitch logo, Mod sword, and Sub star!".to_owned(),
                                emotes: Vec::new(),
                            });
                            self.push_chat_message(UnifiedChatMessage {
                                platform: ChatPlatform::YouTube,
                                author: "LofiFan".to_owned(),
                                author_rgb: [255, 86, 86],
                                badges: vec![ChatBadge::Subscriber],
                                body: "YouTube Live coming in crisp!".to_owned(),
                                emotes: Vec::new(),
                            });
                            self.push_chat_message(UnifiedChatMessage {
                                platform: ChatPlatform::Kick,
                                author: "KickClutch".to_owned(),
                                author_rgb: [83, 252, 24],
                                badges: vec![ChatBadge::Vip],
                                body: "Kick chat merged right alongside Twitch & YT!".to_owned(),
                                emotes: Vec::new(),
                            });
                            self.push_chat_message(UnifiedChatMessage {
                                platform: ChatPlatform::TikTok,
                                author: "NovaTT".to_owned(),
                                author_rgb: [254, 44, 85],
                                badges: Vec::new(),
                                body: "Watching from TikTok Live, zero lag!".to_owned(),
                                emotes: Vec::new(),
                            });
                            toast_msg =
                                Some("Added sample Twitch + YT + Kick + TikTok chat".to_owned());
                        }
                            });
                    }
                    SettingsTab::HotkeysStorage => {
                        let mut hk_on = self.hotkeys.is_enabled();
                        if ui
                            .checkbox(
                                &mut hk_on,
                                "Enable Global In-Game Hotkeys (works even while tabbed into fullscreen games)",
                            )
                            .changed()
                        {
                            self.hotkeys.set_enabled(hk_on);
                            toast_msg = Some(if hk_on {
                                "Global in-game hotkeys enabled".to_owned()
                            } else {
                                "Global in-game hotkeys paused".to_owned()
                            });
                        }
                        if ui
                            .checkbox(
                                &mut self.reduced_motion,
                                "Reduced Motion (snap UI transitions immediately; auto-detects Windows Animation settings)",
                            )
                            .changed()
                        {
                            toast_msg = Some(if self.reduced_motion {
                                "Reduced Motion enabled (instant snaps)".to_owned()
                            } else {
                                "Smooth spring transitions enabled".to_owned()
                            });
                        }
                        ui.add_space(6.0);
                        egui::Frame::new()
                            .fill(theme::ELEVATED)
                            .stroke(Stroke::new(1.0, theme::LINE))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                for &(keys, desc) in HOTKEY_BINDINGS {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(format!("{keys:<24}"))
                                                .monospace()
                                                .strong()
                                                .size(11.5)
                                                .color(theme::ACCENT),
                                        );
                                        ui.label(RichText::new(desc).size(12.0).color(theme::INK));
                                    });
                                }
                            });

                        ui.add_space(10.0);
                        ui.label(
                            RichText::new("PROFILE & STORAGE (D: DRIVE)")
                                .strong()
                                .size(11.0)
                                .color(theme::MUTED),
                        );
                        ui.label(
                            RichText::new(format!(
                                "Config: {}\nRecordings: {}",
                                StudioConfig::default_path().display(),
                                self.recordings_dir.display()
                            ))
                            .monospace()
                            .size(11.0)
                            .color(theme::MUTED),
                        );
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui.button("Save Profile Now").clicked() {
                                match self.save_studio_config() {
                                    Ok(()) => {
                                        toast_msg =
                                            Some("Saved studio profile to D: drive".to_owned());
                                    }
                                    Err(err) => {
                                        toast_msg = Some(format!("Save error: {err}"));
                                    }
                                }
                            }
                            if ui.button("Open Recordings Folder").clicked() {
                                let _ = std::process::Command::new("explorer")
                                    .arg(&self.recordings_dir)
                                    .spawn();
                            }
                        });

                        ui.add_space(12.0);
                        ui.label(
                            RichText::new("APP UPDATES (GITHUB RELEASES)")
                                .strong()
                                .size(11.0)
                                .color(theme::MUTED),
                        );
                        ui.add_space(4.0);
                        let mut trigger_check = false;
                        let mut trigger_install: Option<crate::updater::ReleaseInfo> = None;
                        let mut open_release_url: Option<String> = None;

                        egui::Frame::new()
                            .fill(theme::ELEVATED)
                            .stroke(Stroke::new(1.0, theme::LINE))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(format!(
                                            "Installed: VantaCast v{}",
                                            env!("CARGO_PKG_VERSION")
                                        ))
                                        .strong()
                                        .size(12.0)
                                        .color(theme::INK),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui.small_button("Open Release Page").clicked() {
                                                let url = match &self.updater.state {
                                                    UpdateState::Available { release, .. }
                                                    | UpdateState::Downloading { release, .. } => {
                                                        release.html_url.clone()
                                                    }
                                                    _ => RELEASES_PAGE_URL.to_owned(),
                                                };
                                                open_release_url = Some(url);
                                            }
                                        },
                                    );
                                });
                                ui.add_space(4.0);

                                match &self.updater.state {
                                    UpdateState::Idle => {
                                        ui.label(
                                            RichText::new(
                                                "Checks GitHub Releases only when clicked (0% background overhead in-game).",
                                            )
                                            .size(11.5)
                                            .color(theme::MUTED),
                                        );
                                        ui.add_space(6.0);
                                        if ui.button("Check for Updates").clicked() {
                                            trigger_check = true;
                                        }
                                    }
                                    UpdateState::Checking => {
                                        ui.horizontal(|ui| {
                                            ui.spinner();
                                            ui.label(
                                                RichText::new("Checking GitHub Releases...")
                                                    .size(11.5)
                                                    .color(theme::INK),
                                            );
                                        });
                                    }
                                    UpdateState::UpToDate {
                                        tag,
                                        local_sha_short,
                                    } => {
                                        ui.label(
                                            RichText::new(format!(
                                                "Up to date with {tag} (build {local_sha_short})."
                                            ))
                                            .size(11.5)
                                            .color(theme::OK),
                                        );
                                        ui.add_space(6.0);
                                        if ui.button("Check Again").clicked() {
                                            trigger_check = true;
                                        }
                                    }
                                    UpdateState::Available {
                                        release,
                                        local_sha_short,
                                    } => {
                                        let mb = release.asset_size as f64 / (1024.0 * 1024.0);
                                        let remote_short: String = release
                                            .asset_sha256
                                            .as_deref()
                                            .unwrap_or("latest")
                                            .chars()
                                            .take(8)
                                            .collect();
                                        ui.label(
                                            RichText::new(format!(
                                                "New build ready: {} ({:.1} MB, build {}, current {})",
                                                release.tag_name, mb, remote_short, local_sha_short
                                            ))
                                            .strong()
                                            .size(11.5)
                                            .color(theme::ACCENT),
                                        );
                                        ui.add_space(6.0);
                                        let output_busy = self.is_output_active();
                                        ui.horizontal(|ui| {
                                            let install_btn = ui.add_enabled(
                                                !output_busy,
                                                egui::Button::new(
                                                    RichText::new("Download & Install")
                                                        .strong()
                                                        .color(theme::INK_ON_WHITE),
                                                )
                                                .fill(theme::ACCENT),
                                            );
                                            if install_btn.clicked() {
                                                trigger_install = Some(release.clone());
                                            }
                                            if ui.button("Check Again").clicked() {
                                                trigger_check = true;
                                            }
                                            if output_busy {
                                                ui.label(
                                                    RichText::new(
                                                        "Stop live stream or recording before installing.",
                                                    )
                                                    .size(11.0)
                                                    .color(theme::WARN),
                                                );
                                            }
                                        });
                                    }
                                    UpdateState::Downloading {
                                        release,
                                        downloaded_bytes,
                                        total_bytes,
                                    } => {
                                        let dl_mb = *downloaded_bytes as f64 / (1024.0 * 1024.0);
                                        let tot_mb = *total_bytes as f64 / (1024.0 * 1024.0);
                                        let frac = if *total_bytes > 0 {
                                            (*downloaded_bytes as f32 / *total_bytes as f32)
                                                .clamp(0.0, 1.0)
                                        } else {
                                            0.0
                                        };
                                        ui.label(
                                            RichText::new(format!(
                                                "Downloading {} ({:.1} / {:.1} MB)...",
                                                release.tag_name, dl_mb, tot_mb
                                            ))
                                            .size(11.5)
                                            .color(theme::INK),
                                        );
                                        ui.add_space(4.0);
                                        ui.add(
                                            egui::ProgressBar::new(frac)
                                                .show_percentage()
                                                .desired_height(14.0),
                                        );
                                    }
                                    UpdateState::Restarting { tag } => {
                                        ui.label(
                                            RichText::new(format!(
                                                "Installed {tag} cleanly. Restarting VantaCast..."
                                            ))
                                            .size(11.5)
                                            .color(theme::OK),
                                        );
                                    }
                                    UpdateState::Error(err) => {
                                        ui.label(
                                            RichText::new(format!("Update error: {err}"))
                                                .size(11.5)
                                                .color(theme::WARN),
                                        );
                                        ui.add_space(6.0);
                                        if ui.button("Try Again").clicked() {
                                            trigger_check = true;
                                        }
                                    }
                                }
                            });

                        if trigger_check {
                            self.updater.start_check();
                        }
                        if let Some(rel) = trigger_install {
                            self.updater.start_download_and_install(rel);
                        }
                        if let Some(url) = open_release_url {
                            let _ = connect::open_url_in_browser(&url);
                        }
                    }
                }
            });

        if let Some(msg) = toast_msg {
            self.toast(msg);
        }
        self.show_settings_modal = open;
    }

    /// Clean launch/manual update prompt modal listing every recent update & offering 1-click install.
    pub(super) fn draw_update_prompt_modal(&mut self, ctx: &egui::Context) {
        if !self.updater.prompt_modal_open {
            return;
        }
        let is_downloading = matches!(
            self.updater.state,
            UpdateState::Downloading { .. } | UpdateState::Restarting { .. }
        );
        if !is_downloading && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.updater.prompt_modal_open = false;
            return;
        }

        let mut close_now = false;
        let mut install_release: Option<crate::updater::ReleaseInfo> = None;
        let mut open_url: Option<String> = None;

        egui::Window::new("VantaCast Update Available")
            .order(egui::Order::Foreground)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .fixed_size(egui::vec2(470.0, 340.0))
            .show(ctx, |ui| match &self.updater.state {
                UpdateState::Available {
                    release,
                    local_sha_short,
                } => {
                    let mb = release.asset_size as f64 / (1024.0 * 1024.0);
                    let remote_short: String = release
                        .asset_sha256
                        .as_deref()
                        .unwrap_or("latest")
                        .chars()
                        .take(8)
                        .collect();
                    ui.horizontal(|ui| {
                        icons::draw(ui, icons::IconKind::Bolt, 16.0, theme::ACCENT);
                        ui.label(
                            RichText::new(format!("New build ready: {}", release.tag_name))
                                .strong()
                                .size(14.0)
                                .color(theme::INK),
                        );
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.label(
                                    RichText::new(format!("{mb:.1} MB"))
                                        .monospace()
                                        .size(11.5)
                                        .color(theme::MUTED),
                                );
                            },
                        );
                    });
                    ui.label(
                        RichText::new(format!(
                            "Installed build: {local_sha_short} · Latest build: {remote_short}"
                        ))
                        .monospace()
                        .size(10.5)
                        .color(theme::MUTED),
                    );
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("WHAT'S NEW IN THIS UPDATE")
                            .strong()
                            .size(10.5)
                            .color(theme::MUTED),
                    );
                    ui.add_space(4.0);

                    egui::Frame::new()
                        .fill(theme::BG_DEEP)
                        .stroke(Stroke::new(1.0, theme::LINE))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(egui::Margin::same(10))
                        .show(ui, |ui| {
                            egui::ScrollArea::vertical()
                                .id_salt("update_changelog_scroll")
                                .max_height(170.0)
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    if release.changelog.is_empty() {
                                        ui.label(
                                            RichText::new(
                                                "Performance optimizations, bug fixes, and stability improvements.",
                                            )
                                            .size(12.0)
                                            .color(theme::INK),
                                        );
                                    } else {
                                        for item in &release.changelog {
                                            ui.horizontal_top(|ui| {
                                                ui.label(
                                                    RichText::new("·")
                                                        .strong()
                                                        .size(13.0)
                                                        .color(theme::OK),
                                                );
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(item)
                                                            .size(12.0)
                                                            .color(theme::INK),
                                                    )
                                                    .wrap(),
                                                );
                                            });
                                            ui.add_space(3.0);
                                        }
                                    }
                                });
                        });

                    ui.add_space(10.0);
                    let output_busy = self.is_output_active();
                    if output_busy {
                        ui.label(
                            RichText::new(
                                "Stop your active stream or recording before installing this update.",
                            )
                            .size(11.0)
                            .color(theme::WARN),
                        );
                        ui.add_space(4.0);
                    }
                    ui.separator();
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("View on GitHub").clicked() {
                            open_url = Some(release.html_url.clone());
                        }
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                if ui
                                    .add_enabled(
                                        !output_busy,
                                        egui::Button::new(
                                            RichText::new("Update Now")
                                                .strong()
                                                .color(theme::INK_ON_WHITE),
                                        )
                                        .fill(theme::ACCENT),
                                    )
                                    .clicked()
                                {
                                    install_release = Some(release.clone());
                                }
                                if ui.button("Not Now").clicked() {
                                    close_now = true;
                                }
                            },
                        );
                    });
                }
                UpdateState::Downloading {
                    release,
                    downloaded_bytes,
                    total_bytes,
                } => {
                    let dl_mb = *downloaded_bytes as f64 / (1024.0 * 1024.0);
                    let tot_mb = *total_bytes as f64 / (1024.0 * 1024.0);
                    let frac = if *total_bytes > 0 {
                        (*downloaded_bytes as f32 / *total_bytes as f32).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    ui.label(
                        RichText::new(format!("Downloading {}...", release.tag_name))
                            .strong()
                            .size(14.0)
                            .color(theme::INK),
                    );
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(format!(
                            "{dl_mb:.1} / {tot_mb:.1} MB (verifying SHA-256 before relaunch)"
                        ))
                        .monospace()
                        .size(11.5)
                        .color(theme::MUTED),
                    );
                    ui.add_space(10.0);
                    ui.add(
                        egui::ProgressBar::new(frac)
                            .show_percentage()
                            .desired_height(18.0),
                    );
                }
                UpdateState::Restarting { tag } => {
                    ui.label(
                        RichText::new(format!("Installed {tag} cleanly! Restarting VantaCast..."))
                            .strong()
                            .size(13.5)
                            .color(theme::OK),
                    );
                }
                UpdateState::Error(err) => {
                    ui.label(
                        RichText::new(format!("Update failed: {err}"))
                            .size(12.0)
                            .color(theme::WARN),
                    );
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.button("Open Release Page").clicked() {
                            open_url = Some(RELEASES_PAGE_URL.to_owned());
                        }
                        if ui.button("Close").clicked() {
                            close_now = true;
                        }
                    });
                }
                _ => {
                    close_now = true;
                }
            });

        if close_now {
            self.updater.prompt_modal_open = false;
        }
        if let Some(rel) = install_release {
            self.updater.start_download_and_install(rel);
        }
        if let Some(url) = open_url {
            let _ = connect::open_url_in_browser(&url);
        }
    }

    /// Clean popup confirmation dialog explaining TikFinity external performance impact before connecting.
    pub(super) fn draw_tikfinity_confirm_modal(&mut self, ctx: &egui::Context) {
        if !self.show_tikfinity_confirm_modal {
            return;
        }

        let mut confirm = false;
        let mut cancel = ctx.input(|i| i.key_pressed(egui::Key::Escape));

        egui::Window::new("TikTok Live — Performance Notice")
            .order(egui::Order::Tooltip)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .fixed_size(egui::vec2(430.0, 180.0))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    icons::draw_chat_platform_logo(ui, ChatPlatform::TikTok, 20.0);
                    ui.label(
                        RichText::new("External TikFinity Relay Required")
                            .strong()
                            .size(13.5)
                            .color(theme::WARN),
                    );
                });
                ui.add_space(6.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "TikTok does not offer a public chat API, so VantaCast connects to TikFinity running locally (~150–300 MB RAM, ~1% CPU).\n\nFor ~0 ms in-game input delay: keep TikFinity minimized to the tray with Hardware Acceleration OFF and TikFinity overlays disabled.",
                        )
                        .size(12.0)
                        .color(theme::INK),
                    )
                    .wrap(),
                );
                ui.add_space(12.0);
                ui.separator();
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Confirm & Connect")
                                        .strong()
                                        .color(theme::INK_ON_WHITE),
                                )
                                .fill(theme::ACCENT),
                            )
                            .clicked()
                        {
                            confirm = true;
                        }
                        if ui.button("Cancel").clicked() {
                            cancel = true;
                        }
                    });
                });
            });

        if confirm {
            self.show_tikfinity_confirm_modal = false;
            if self.tiktok_bridge_draft.trim().is_empty() {
                self.tiktok_bridge_draft = DEFAULT_TIKFINITY_WS_URL.to_owned();
            }
            match self
                .chat_manager
                .connect_tiktok_relay(&self.tiktok_bridge_draft)
            {
                Ok(()) => self.toast("Linking to TikFinity on local WebSocket..."),
                Err(err) => self.toast(err.to_string()),
            }
        } else if cancel {
            self.show_tikfinity_confirm_modal = false;
        }
    }

}
