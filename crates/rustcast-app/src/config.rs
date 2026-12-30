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
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const VAULT_ENTROPY: &[u8] = b"VantaCast-LocalSecretVault-v1";

/// Returns the private per-user Windows path for the DPAPI-encrypted local credential vault
/// (`%LOCALAPPDATA%\VantaCast\vault.dpapi`), stored outside the portable app folder so copying
/// or sharing VantaCast never leaks Twitch Auth tokens or RTMP stream keys.
pub fn default_vault_path() -> PathBuf {
    if let Ok(local_app) = std::env::var("LOCALAPPDATA")
        && !local_app.trim().is_empty()
    {
        return PathBuf::from(local_app).join("VantaCast").join("vault.dpapi");
    }
    resolve_data_root().join("config").join("vault.dpapi")
}

/// Sensitive user credentials stored encrypted via Windows DPAPI (Current-User scope).
/// Bound to the logged-in Windows user account on this PC — unreadable on any other PC or user.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalSecretVault {
    #[serde(default)]
    pub twitch_oauth: String,
    #[serde(default)]
    pub twitch_refresh_token: String,
    #[serde(default)]
    pub twitch_channel: String,
    #[serde(default)]
    pub twitch_username: String,
    #[serde(default)]
    pub stream_keys: BTreeMap<u64, String>,
    #[serde(default)]
    pub platform_stream_keys: BTreeMap<String, String>,
}

impl LocalSecretVault {
    pub fn load_default() -> Option<Self> {
        Self::load_from(&default_vault_path())
    }

    pub fn load_from(path: &Path) -> Option<Self> {
        let encrypted = std::fs::read(path).ok()?;
        let plaintext = dpapi_decrypt(&encrypted).ok()?;
        serde_json::from_slice(&plaintext).ok()
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("create vault dir: {e}"))?;
        }
        let json = serde_json::to_vec(self).map_err(|e| format!("serialize vault: {e}"))?;
        let encrypted = dpapi_encrypt(&json)?;
        std::fs::write(path, encrypted).map_err(|e| format!("write vault: {e}"))?;
        Ok(())
    }
}

fn dpapi_encrypt(plaintext: &[u8]) -> Result<Vec<u8>, String> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
    };

    let mut in_buf = plaintext.to_vec();
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: in_buf.len() as u32,
        pbData: in_buf.as_mut_ptr(),
    };
    let mut entropy_buf = VAULT_ENTROPY.to_vec();
    let entropy_blob = CRYPT_INTEGER_BLOB {
        cbData: entropy_buf.len() as u32,
        pbData: entropy_buf.as_mut_ptr(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();

    // SAFETY: Buffers remain valid during CryptProtectData; DPAPI-allocated output is copied and freed.
    unsafe {
        CryptProtectData(
            &in_blob,
            windows::core::PCWSTR::null(),
            Some(&entropy_blob),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
        .map_err(|e| format!("DPAPI encrypt failed: {e}"))?;

        let encrypted = if out_blob.pbData.is_null() || out_blob.cbData == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize).to_vec()
        };
        if !out_blob.pbData.is_null() {
            let _ = LocalFree(Some(HLOCAL(out_blob.pbData.cast())));
        }
        Ok(encrypted)
    }
}

fn dpapi_decrypt(ciphertext: &[u8]) -> Result<Vec<u8>, String> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
    };

    if ciphertext.is_empty() {
        return Err("empty encrypted vault".to_owned());
    }
    let mut in_buf = ciphertext.to_vec();
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: in_buf.len() as u32,
        pbData: in_buf.as_mut_ptr(),
    };
    let mut entropy_buf = VAULT_ENTROPY.to_vec();
    let entropy_blob = CRYPT_INTEGER_BLOB {
        cbData: entropy_buf.len() as u32,
        pbData: entropy_buf.as_mut_ptr(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();

    // SAFETY: Buffers remain valid during CryptUnprotectData; DPAPI-allocated output is copied and freed.
    unsafe {
        CryptUnprotectData(
            &in_blob,
            None,
            Some(&entropy_blob),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
        .map_err(|e| format!("DPAPI decrypt failed: {e}"))?;

        let decrypted = if out_blob.pbData.is_null() || out_blob.cbData == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize).to_vec()
        };
        if !out_blob.pbData.is_null() {
            let _ = LocalFree(Some(HLOCAL(out_blob.pbData.cast())));
        }
        Ok(decrypted)
    }
}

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
    pub twitch_refresh_token: String,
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

    fn vault_path_for(config_path: &Path) -> PathBuf {
        if config_path == Self::default_path() {
            default_vault_path()
        } else {
            config_path.with_extension("dpapi")
        }
    }

    pub fn load_from(path: &Path) -> Option<Self> {
        let vault_path = Self::vault_path_for(path);
        Self::load_from_with_vault(path, &vault_path)
    }

    pub fn load_from_with_vault(path: &Path, vault_path: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        let mut cfg: Self = serde_json::from_str(&raw).ok()?;
        let had_legacy_plaintext = !cfg.twitch_oauth.trim().is_empty()
            || !cfg.twitch_refresh_token.trim().is_empty()
            || cfg
                .stream_targets
                .iter()
                .any(|t| !t.stream_key.trim().is_empty());

        if let Some(vault) = LocalSecretVault::load_from(vault_path) {
            if cfg.twitch_oauth.trim().is_empty() && !vault.twitch_oauth.trim().is_empty() {
                cfg.twitch_oauth = vault.twitch_oauth;
            }
            if cfg.twitch_refresh_token.trim().is_empty()
                && !vault.twitch_refresh_token.trim().is_empty()
            {
                cfg.twitch_refresh_token = vault.twitch_refresh_token;
            }
            if cfg.twitch_channel.trim().is_empty() && !vault.twitch_channel.trim().is_empty() {
                cfg.twitch_channel = vault.twitch_channel;
            }
            if cfg.twitch_username.trim().is_empty() && !vault.twitch_username.trim().is_empty() {
                cfg.twitch_username = vault.twitch_username;
            }
            for t in &mut cfg.stream_targets {
                if t.stream_key.trim().is_empty() {
                    if let Some(k) = vault.stream_keys.get(&t.id)
                        && !k.trim().is_empty()
                    {
                        t.stream_key = k.clone();
                    } else if let Some(k) = vault.platform_stream_keys.get(&t.platform)
                        && !k.trim().is_empty()
                    {
                        t.stream_key = k.clone();
                    }
                }
            }
        }

        // Automatically migrate legacy plaintext tokens/keys into the DPAPI vault & scrub studio.json
        if had_legacy_plaintext {
            let _ = cfg.save_to_with_vault(path, vault_path);
        }

        Some(cfg)
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        let vault_path = Self::vault_path_for(path);
        self.save_to_with_vault(path, &vault_path)
    }

    pub fn save_to_with_vault(&self, path: &Path, vault_path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("create config dir: {e}"))?;
        }

        // 1. Encrypt all sensitive credentials (Twitch Auth + Refresh + RTMP stream keys) via Windows DPAPI
        let mut vault = LocalSecretVault {
            twitch_oauth: self.twitch_oauth.clone(),
            twitch_refresh_token: self.twitch_refresh_token.clone(),
            twitch_channel: self.twitch_channel.clone(),
            twitch_username: self.twitch_username.clone(),
            stream_keys: BTreeMap::new(),
            platform_stream_keys: BTreeMap::new(),
        };
        for t in &self.stream_targets {
            if !t.stream_key.trim().is_empty() {
                vault.stream_keys.insert(t.id, t.stream_key.clone());
                vault
                    .platform_stream_keys
                    .insert(t.platform.clone(), t.stream_key.clone());
            }
        }
        vault.save_to(vault_path)?;

        // 2. Scrub secrets out of studio.json so zero plaintext tokens/keys touch the app folder
        let mut scrubbed = self.clone();
        scrubbed.twitch_oauth.clear();
        scrubbed.twitch_refresh_token.clear();
        for t in &mut scrubbed.stream_targets {
            t.stream_key.clear();
        }
        let json =
            serde_json::to_string_pretty(&scrubbed).map_err(|e| format!("serialize config: {e}"))?;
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
                stream_key: "live_secret_key_999".to_owned(),
                enabled: true,
                canvas: Some(CanvasTarget::Landscape),
            }],
            twitch_channel: "shroud".to_owned(),
            twitch_username: "shroud".to_owned(),
            twitch_oauth: "oauth:super_secret_token_123".to_owned(),
            twitch_refresh_token: "refresh_secret_789".to_owned(),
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
        let tmp_vault = tmp.with_extension("dpapi");
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(&tmp_vault);

        cfg.save_to(&tmp).expect("save config");

        // Verify zero plaintext secrets leaked into studio.json or raw vault bytes
        let raw_json = std::fs::read_to_string(&tmp).expect("read json");
        assert!(!raw_json.contains("super_secret_token_123"));
        assert!(!raw_json.contains("live_secret_key_999"));
        let raw_vault = std::fs::read(&tmp_vault).expect("read encrypted vault");
        assert!(!raw_vault.windows(12).any(|w| w == b"super_secret"));
        assert!(!raw_vault.windows(11).any(|w| w == b"live_secret"));

        let loaded = StudioConfig::load_from(&tmp).expect("load config");
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(&tmp_vault);
        assert_eq!(loaded, cfg);
    }

    #[test]
    fn dpapi_vault_migrates_legacy_plaintext_config_and_rejects_tampered_bytes() {
        let tmp = std::env::temp_dir().join("rustcast_legacy_migrate_test.json");
        let tmp_vault = tmp.with_extension("dpapi");
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(&tmp_vault);

        let mut cfg = StudioConfig {
            canvas_preset: CanvasPreset::Landscape16x9,
            landscape_res: LandscapeResolution::P1080,
            vertical_res: VerticalResolution::P1080,
            output_fps: 60,
            dual_canvas_view: false,
            show_creator_rail: true,
            hotkeys_enabled: true,
            stream_bitrate_kbps: 6000,
            stream_delay_secs: 0,
            broadcast: BroadcastInfo::default(),
            scenes: Vec::new(),
            active_scene: 0,
            audio_tracks: Vec::new(),
            stream_targets: vec![SavedStreamTarget {
                id: 1,
                platform: "twitch".to_owned(),
                name: "Twitch".to_owned(),
                ingest_url: "rtmp://live.twitch.tv/app".to_owned(),
                stream_key: "live_legacy_key_42".to_owned(),
                enabled: true,
                canvas: Some(CanvasTarget::Landscape),
            }],
            twitch_channel: "kkaiserr1".to_owned(),
            twitch_username: "kkaiserr1".to_owned(),
            twitch_oauth: "oauth:legacy_token_abc".to_owned(),
            twitch_refresh_token: String::new(),
            tiktok_ws_relay: String::new(),
            youtube_channel: String::new(),
            kick_channel: String::new(),
            auto_connect_chat: true,
            reduced_motion: false,
            auto_gaming_mode: true,
            chat_hud: ChatHudConfig::default(),
            privacy_shield_enabled: false,
            privacy_shield_game: "VALORANT".to_owned(),
            privacy_shield_allowed: Vec::new(),
            privacy_screen_path: String::new(),
            on_stream_alerts: true,
            alert_sound: AlertSoundConfig::default(),
        };

        // Write legacy plaintext JSON directly (no vault file yet)
        let legacy_json = serde_json::to_string_pretty(&cfg).unwrap();
        std::fs::write(&tmp, legacy_json).unwrap();

        // Loading must restore secrets AND auto-migrate them into DPAPI vault, scrubbing JSON
        let loaded = StudioConfig::load_from(&tmp).expect("migrate legacy config");
        assert_eq!(loaded.twitch_oauth, "oauth:legacy_token_abc");
        assert_eq!(loaded.stream_targets[0].stream_key, "live_legacy_key_42");
        assert!(tmp_vault.exists());

        let scrubbed_json = std::fs::read_to_string(&tmp).unwrap();
        assert!(!scrubbed_json.contains("legacy_token_abc"));
        assert!(!scrubbed_json.contains("live_legacy_key_42"));

        // Corrupting vault bytes must fail decryption safely without panicking
        assert!(dpapi_decrypt(b"not-valid-dpapi-ciphertext").is_err());

        cfg.twitch_oauth.clear();
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(&tmp_vault);
    }
}
