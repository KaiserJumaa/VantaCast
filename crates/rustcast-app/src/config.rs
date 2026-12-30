//! Automatic JSON persistence for VantaCast scenes, imported overlays, audio tracks,
//! stream targets, chat settings, stream delay, and hotkeys.
//!
//! Keeps `D:\Projects\rustcast` automatically when running from the local dev workspace,
//! and stores portable `config/studio.json` + `recordings/` next to `VantaCast.exe` on any other PC.

use rustcast_audio::{AlertSoundTone, AudioDeviceKind};
use rustcast_chat::ActivityKind;
use rustcast_core::{CanvasPreset, CanvasTarget, LandscapeResolution, Scene, VerticalResolution};
use rustcast_output::{StreamPlatform, StreamTarget};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

fn default_output_fps() -> u32 {
    60
}

/// Resolves the portable root folder for `config/` and `recordings/`:
/// - Inside a Cargo workspace (`.../target/{release,debug}/VantaCast.exe`), uses the repo root
///   (e.g. `D:\Projects\rustcast`) so dev & release builds share the same studio config on `D:`.
/// - When distributed as a standalone `VantaCast.exe` (e.g. to a friend's PC), uses the folder
///   containing `VantaCast.exe` (falling back to `%LOCALAPPDATA%\VantaCast` if unavailable).
pub fn resolve_data_root() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        if let Some(target_dir) = exe_dir.parent()
            && target_dir
                .file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case("target"))
            && let Some(repo_root) = target_dir.parent()
            && repo_root.join("Cargo.toml").exists()
        {
            return repo_root.to_path_buf();
        }
        return exe_dir.to_path_buf();
    }
    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(local_app).join("VantaCast");
    }
    PathBuf::from(".")
}

pub fn default_recordings_dir() -> PathBuf {
    resolve_data_root().join("recordings")
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SavedAudioTrack {
    pub id: u64,
    pub label: String,
    pub is_mic: bool,
    pub selected_device_id: Option<String>,
    pub volume: f32,
    pub muted: bool,
    pub noise_gate: bool,
}

impl SavedAudioTrack {
    pub fn kind(&self) -> AudioDeviceKind {
        if self.is_mic {
            AudioDeviceKind::InputMic
        } else {
            AudioDeviceKind::OutputLoopback
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SavedStreamTarget {
    pub id: u64,
    pub platform: String,
    pub name: String,
    pub ingest_url: String,
    pub stream_key: String,
    pub enabled: bool,
    #[serde(default)]
    pub canvas: Option<CanvasTarget>,
}

impl SavedStreamTarget {
    pub fn from_target(t: &StreamTarget) -> Self {
        let plat = match t.platform {
            StreamPlatform::Twitch => "twitch",
            StreamPlatform::TikTok => "tiktok",
            StreamPlatform::YouTube => "youtube",
            StreamPlatform::Kick => "kick",
            StreamPlatform::Custom => "custom",
        };
        Self {
            id: t.id,
            platform: plat.to_owned(),
            name: t.name.clone(),
            ingest_url: t.ingest_url.clone(),
            stream_key: t.stream_key.clone(),
            enabled: t.enabled,
            canvas: Some(t.canvas),
        }
    }

    pub fn into_target(self) -> StreamTarget {
        let platform = match self.platform.as_str() {
            "twitch" => StreamPlatform::Twitch,
            "tiktok" => StreamPlatform::TikTok,
            "youtube" => StreamPlatform::YouTube,
            "kick" => StreamPlatform::Kick,
            _ => StreamPlatform::Custom,
        };
        StreamTarget {
            id: self.id,
            platform,
            name: self.name,
            ingest_url: self.ingest_url,
            stream_key: self.stream_key,
            enabled: self.enabled,
            canvas: self.canvas.unwrap_or_else(|| platform.default_canvas()),
        }
    }
}

fn default_privacy_game() -> String {
    "VALORANT".to_owned()
}

fn default_stream_language() -> String {
    "English".to_owned()
}

fn default_true_flag() -> bool {
    true
}

fn default_hud_opacity() -> f32 {
    0.92
}

fn default_hud_width() -> i32 {
    380
}

fn default_hud_height() -> i32 {
    300
}

fn default_hud_font() -> i32 {
    16
}

fn default_hud_auto_hide_secs() -> u32 {
    60
}

fn default_alert_sound_volume() -> f32 {
    0.65
}

/// Where alert sound effects are routed when a viewer follows, subs, gifts, or donates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AlertSoundRouting {
    /// Plays to your headphones AND injects into stream audio (works with VoiceMeeter or muted desktop).
    #[default]
    HeadphonesAndStream,
    /// Injects straight into stream audio only (zero distraction over Valorant footsteps).
    StreamOnly,
    /// Plays to your headphones only (use if your Desktop Audio track already captures system output).
    HeadphonesOnly,
}

/// Per-user alert sound effect configuration (built-in chime by default, plus optional custom audio files).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AlertSoundConfig {
    #[serde(default = "default_true_flag")]
    pub enabled: bool,
    #[serde(default = "default_alert_sound_volume")]
    pub volume: f32,
    #[serde(default)]
    pub routing: AlertSoundRouting,
    /// Default custom sound file for all alerts (empty = built-in VantaCast chime).
    #[serde(default)]
    pub default_sound_path: String,
    /// Optional override for Follows & Raids (empty = uses Default sound).
    #[serde(default)]
    pub follow_sound_path: String,
    /// Optional override for Subs & Gift Subs (empty = uses Default sound).
    #[serde(default)]
    pub sub_sound_path: String,
    /// Optional override for Bits, Donations, and TikTok Gifts (empty = uses Default sound).
    #[serde(default)]
    pub gift_donation_sound_path: String,
}

impl Default for AlertSoundConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            volume: default_alert_sound_volume(),
            routing: AlertSoundRouting::HeadphonesAndStream,
            default_sound_path: String::new(),
            follow_sound_path: String::new(),
            sub_sound_path: String::new(),
            gift_donation_sound_path: String::new(),
        }
    }
}

impl AlertSoundConfig {
    /// Resolves the custom audio file path for an alert event (specific override, then default).
    pub fn custom_path_for(&self, kind: ActivityKind) -> Option<&str> {
        let specific = match kind {
            ActivityKind::Follow | ActivityKind::Raid => self.follow_sound_path.trim(),
            ActivityKind::Sub | ActivityKind::GiftSub => self.sub_sound_path.trim(),
            ActivityKind::Bits | ActivityKind::TikTokGift | ActivityKind::TikTokLike => {
                self.gift_donation_sound_path.trim()
            }
            ActivityKind::System => "",
        };
        if !specific.is_empty() {
            return Some(specific);
        }
        let def = self.default_sound_path.trim();
        (!def.is_empty()).then_some(def)
    }

    pub fn default_tone_for(kind: ActivityKind) -> AlertSoundTone {
        match kind {
            ActivityKind::Follow | ActivityKind::Raid => AlertSoundTone::Follow,
            ActivityKind::Sub | ActivityKind::GiftSub => AlertSoundTone::Sub,
            ActivityKind::Bits | ActivityKind::TikTokGift | ActivityKind::TikTokLike => {
                AlertSoundTone::GiftOrDonation
            }
            ActivityKind::System => AlertSoundTone::Default,
        }
    }
}

/// Legacy fallback anchor corner for the 1-monitor Chat HUD when `pos_x`/`pos_y` are unset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum HudCorner {
    TopLeft,
    #[default]
    TopRight,
    BottomLeft,
    BottomRight,
}

/// Settings for the 1-monitor transparent click-through in-game Chat HUD overlay.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChatHudConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_hud_opacity")]
    pub opacity: f32,
    #[serde(default)]
    pub corner: HudCorner,
    /// Free-roam screen X coordinate (saved when user drags the HUD anywhere on screen).
    #[serde(default)]
    pub pos_x: Option<i32>,
    /// Free-roam screen Y coordinate (saved when user drags the HUD anywhere on screen).
    #[serde(default)]
    pub pos_y: Option<i32>,
    #[serde(default = "default_hud_width")]
    pub width: i32,
    #[serde(default = "default_hud_height")]
    pub height: i32,
    #[serde(default = "default_hud_font")]
    pub font_size: i32,
    #[serde(default = "default_true_flag")]
    pub hide_from_capture: bool,
    #[serde(default = "default_true_flag")]
    pub click_through: bool,
    /// Seconds before old chat messages disappear from the floating HUD (`0` = Never).
    #[serde(default = "default_hud_auto_hide_secs")]
    pub auto_hide_secs: u32,
    /// Render Twitch & 7TV emote pictures inline in the transparent Chat HUD (cached static sprites, 0% GPU).
    #[serde(default = "default_true_flag")]
    pub show_emotes: bool,
}

impl Default for ChatHudConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            opacity: default_hud_opacity(),
            corner: HudCorner::TopRight,
            pos_x: None,
            pos_y: None,
            width: default_hud_width(),
            height: default_hud_height(),
            font_size: default_hud_font(),
            hide_from_capture: true,
            click_through: true,
            auto_hide_secs: default_hud_auto_hide_secs(),
            show_emotes: true,
        }
    }
}

/// Saved pre-flight broadcast metadata (shared OR independent per-platform Title & Game/Genre).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BroadcastInfo {
    #[serde(default = "default_true_flag")]
    pub same_for_all: bool,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub twitch_title: String,
    #[serde(default)]
    pub twitch_category: String,
    #[serde(default)]
    pub youtube_title: String,
    #[serde(default)]
    pub youtube_category: String,
    #[serde(default)]
    pub tiktok_title: String,
    #[serde(default)]
    pub tiktok_category: String,
    #[serde(default)]
    pub kick_title: String,
    #[serde(default)]
    pub kick_category: String,
    #[serde(default)]
    pub tags: String,
    #[serde(default = "default_stream_language")]
    pub language: String,
    #[serde(default)]
    pub mature_content: bool,
}

impl BroadcastInfo {
    pub fn title_for(&self, platform: StreamPlatform) -> &str {
        if self.same_for_all {
            return self.title.trim();
        }
        let custom = match platform {
            StreamPlatform::Twitch => self.twitch_title.trim(),
            StreamPlatform::YouTube => self.youtube_title.trim(),
            StreamPlatform::TikTok => self.tiktok_title.trim(),
            StreamPlatform::Kick => self.kick_title.trim(),
            StreamPlatform::Custom => self.title.trim(),
        };
        if custom.is_empty() {
            self.title.trim()
        } else {
            custom
        }
    }

    pub fn category_for(&self, platform: StreamPlatform) -> &str {
        if self.same_for_all {
            return self.category.trim();
        }
        let custom = match platform {
            StreamPlatform::Twitch => self.twitch_category.trim(),
            StreamPlatform::YouTube => self.youtube_category.trim(),
            StreamPlatform::TikTok => self.tiktok_category.trim(),
            StreamPlatform::Kick => self.kick_category.trim(),
            StreamPlatform::Custom => self.category.trim(),
        };
        if custom.is_empty() {
            self.category.trim()
        } else {
            custom
        }
    }
}

impl Default for BroadcastInfo {
    fn default() -> Self {
        Self {
            same_for_all: true,
            title: "Live Gaming Stream".to_owned(),
            category: "Just Chatting".to_owned(),
            twitch_title: String::new(),
            twitch_category: String::new(),
            youtube_title: String::new(),
            youtube_category: String::new(),
            tiktok_title: String::new(),
            tiktok_category: String::new(),
            kick_title: String::new(),
            kick_category: String::new(),
            tags: "English, Gaming".to_owned(),
            language: default_stream_language(),
            mature_content: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StudioConfig {
    pub canvas_preset: CanvasPreset,
    #[serde(default)]
    pub landscape_res: LandscapeResolution,
    #[serde(default)]
    pub vertical_res: VerticalResolution,
    #[serde(default = "default_output_fps")]
    pub output_fps: u32,
    #[serde(default)]
    pub dual_canvas_view: bool,
    pub show_creator_rail: bool,
    pub hotkeys_enabled: bool,
    pub stream_bitrate_kbps: u32,
    #[serde(default)]
    pub stream_delay_secs: u32,
    #[serde(default)]
    pub broadcast: BroadcastInfo,
    pub scenes: Vec<Scene>,
    pub active_scene: usize,
    pub audio_tracks: Vec<SavedAudioTrack>,
    pub stream_targets: Vec<SavedStreamTarget>,
    pub twitch_channel: String,
    pub twitch_username: String,
    #[serde(default)]
    pub twitch_oauth: String,
    #[serde(default)]
    pub tiktok_ws_relay: String,
    #[serde(default)]
    pub youtube_channel: String,
    #[serde(default)]
    pub kick_channel: String,
    #[serde(default = "default_true_flag")]
    pub auto_connect_chat: bool,
    #[serde(default)]
    pub reduced_motion: bool,
    #[serde(default = "default_true_flag")]
    pub auto_gaming_mode: bool,
    #[serde(default)]
    pub chat_hud: ChatHudConfig,
    #[serde(default)]
    pub privacy_shield_enabled: bool,
    #[serde(default = "default_privacy_game")]
    pub privacy_shield_game: String,
    #[serde(default)]
    pub privacy_shield_allowed: Vec<String>,
    #[serde(default)]
    pub privacy_screen_path: String,
    #[serde(default = "default_true_flag")]
    pub on_stream_alerts: bool,
    #[serde(default)]
    pub alert_sound: AlertSoundConfig,
}

impl StudioConfig {
    pub fn default_path() -> PathBuf {
        resolve_data_root().join("config").join("studio.json")
    }

    pub fn load_from(path: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&raw).ok()
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("create config dir: {e}"))?;
        }
        let json =
            serde_json::to_string_pretty(self).map_err(|e| format!("serialize config: {e}"))?;
        std::fs::write(path, json).map_err(|e| format!("write config: {e}"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustcast_core::{Layer, LayerKind, LayerTransform};

    #[test]
    fn studio_config_round_trips_scenes_web_overlays_and_chat_settings() {
        let cfg = StudioConfig {
            canvas_preset: CanvasPreset::Landscape16x9,
            landscape_res: LandscapeResolution::P1080,
            vertical_res: VerticalResolution::P1080,
            output_fps: 60,
            dual_canvas_view: true,
            show_creator_rail: true,
            hotkeys_enabled: true,
            stream_bitrate_kbps: 6000,
            stream_delay_secs: 30,
            broadcast: BroadcastInfo {
                same_for_all: false,
                title: "Valorant Ranked to Immortal".to_owned(),
                category: "Valorant".to_owned(),
                twitch_title: "Bloodborne First Playthrough! [Twitch]".to_owned(),
                twitch_category: "Bloodborne".to_owned(),
                youtube_title: "Bloodborne Live Stream (1080p60)".to_owned(),
                youtube_category: "Bloodborne".to_owned(),
                tiktok_title: String::new(),
                tiktok_category: String::new(),
                kick_title: String::new(),
                kick_category: String::new(),
                tags: "English, Ranked, FPS".to_owned(),
                language: "English".to_owned(),
                mature_content: false,
            },
            scenes: vec![Scene {
                id: 1,
                name: "Main Gameplay".to_owned(),
                layers: vec![
                    Layer {
                        id: 10,
                        name: "Display".to_owned(),
                        kind: LayerKind::DisplayCapture { monitor_index: 0 },
                        transform: LayerTransform::fullscreen(),
                        vertical_transform: None,
                        visible: true,
                        visible_vertical: true,
                        locked: false,
                    },
                    Layer {
                        id: 11,
                        name: "Valorant Rank Overlay".to_owned(),
                        kind: LayerKind::WebOverlay {
                            url: "https://example.com/val-rank".to_owned(),
                            width: 520,
                            height: 160,
                            refresh_secs: 15,
                        },
                        transform: LayerTransform::from_box(0.03, 0.04, 0.27, 0.15, 1.0, 0.0),
                        vertical_transform: None,
                        visible: true,
                        visible_vertical: true,
                        locked: true,
                    },
                ],
            }],
            active_scene: 0,
            audio_tracks: vec![SavedAudioTrack {
                id: 1,
                label: "Microphone".to_owned(),
                is_mic: true,
                selected_device_id: None,
                volume: 0.9,
                muted: false,
                noise_gate: true,
            }],
            stream_targets: vec![SavedStreamTarget {
                id: 1,
                platform: "twitch".to_owned(),
                name: "Twitch".to_owned(),
                ingest_url: "rtmp://live.twitch.tv/app".to_owned(),
                stream_key: String::new(),
                enabled: true,
                canvas: Some(CanvasTarget::Landscape),
            }],
            twitch_channel: "shroud".to_owned(),
            twitch_username: String::new(),
            twitch_oauth: String::new(),
            tiktok_ws_relay: "ws://127.0.0.1:21213/".to_owned(),
            youtube_channel: "@LofiGirl".to_owned(),
            kick_channel: "xqc".to_owned(),
            auto_connect_chat: true,
            reduced_motion: false,
            auto_gaming_mode: true,
            chat_hud: ChatHudConfig::default(),
            privacy_shield_enabled: true,
            privacy_shield_game: "VALORANT".to_owned(),
            privacy_shield_allowed: vec!["VALORANT".to_owned(), "Discord".to_owned()],
            privacy_screen_path: "D:\\media\\brb.gif".to_owned(),
            on_stream_alerts: true,
            alert_sound: AlertSoundConfig {
                enabled: true,
                volume: 0.72,
                routing: AlertSoundRouting::StreamOnly,
                default_sound_path: "D:\\sounds\\alert.mp3".to_owned(),
                follow_sound_path: String::new(),
                sub_sound_path: "D:\\sounds\\sub.wav".to_owned(),
                gift_donation_sound_path: String::new(),
            },
        };

        let tmp = std::env::temp_dir().join("rustcast_config_test.json");
        cfg.save_to(&tmp).expect("save config");
        let loaded = StudioConfig::load_from(&tmp).expect("load config");
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(loaded, cfg);
    }
}
