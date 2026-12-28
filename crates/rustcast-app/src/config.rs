//! Automatic JSON persistence for RustCast scenes, imported overlays, audio tracks,
//! stream targets, chat settings, and hotkeys on `D:\Projects\rustcast\config\studio.json`.

use rustcast_audio::AudioDeviceKind;
use rustcast_core::{CanvasPreset, CanvasTarget, LandscapeResolution, Scene, VerticalResolution};
use rustcast_output::{StreamPlatform, StreamTarget};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

fn default_output_fps() -> u32 {
    60
}

pub const DEFAULT_CONFIG_PATH: &str = r"D:\Projects\rustcast\config\studio.json";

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

fn default_stream_language() -> String {
    "English".to_owned()
}

/// Saved pre-flight broadcast metadata (Stream Name, Game/Genre, Tags, Language).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BroadcastInfo {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub tags: String,
    #[serde(default = "default_stream_language")]
    pub language: String,
    #[serde(default)]
    pub mature_content: bool,
}

impl Default for BroadcastInfo {
    fn default() -> Self {
        Self {
            title: "Live Gaming Stream".to_owned(),
            category: "Just Chatting".to_owned(),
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
    pub broadcast: BroadcastInfo,
    pub scenes: Vec<Scene>,
    pub active_scene: usize,
    pub audio_tracks: Vec<SavedAudioTrack>,
    pub stream_targets: Vec<SavedStreamTarget>,
    pub twitch_channel: String,
    pub twitch_username: String,
    #[serde(default)]
    pub tiktok_ws_relay: String,
    #[serde(default)]
    pub youtube_channel: String,
    #[serde(default)]
    pub kick_channel: String,
    pub auto_connect_chat: bool,
    #[serde(default)]
    pub reduced_motion: bool,
}

impl StudioConfig {
    pub fn default_path() -> PathBuf {
        PathBuf::from(DEFAULT_CONFIG_PATH)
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
            broadcast: BroadcastInfo {
                title: "Valorant Ranked to Immortal".to_owned(),
                category: "Valorant".to_owned(),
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
            tiktok_ws_relay: "ws://127.0.0.1:21213/".to_owned(),
            youtube_channel: "@LofiGirl".to_owned(),
            kick_channel: "xqc".to_owned(),
            auto_connect_chat: true,
            reduced_motion: false,
        };

        let tmp = std::env::temp_dir().join("rustcast_config_test.json");
        cfg.save_to(&tmp).expect("save config");
        let loaded = StudioConfig::load_from(&tmp).expect("load config");
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(loaded, cfg);
    }
}
