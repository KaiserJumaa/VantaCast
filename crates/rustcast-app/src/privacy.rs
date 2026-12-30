//! Multi-source Privacy Shield allow-list model.
//!
//! Lets the streamer pick 1, 2, or N allowed windows/games (just like adding sources),
//! while automatically hiding every excluded window (Chrome tabs, DMs, desktop) on stream
//! whenever Primary Display DXGI capture is active.

use image::AnimationDecoder;
use image::codecs::gif::GifDecoder;
use image::imageops::FilterType;
use rustcast_encode::GpuPrivacyFrame;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::BufReader;
use std::path::Path;

/// Persisted multi-source Privacy Shield allow-list configuration + optional custom image/GIF path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrivacyShieldConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub allowed_sources: Vec<String>,
    /// Optional custom PNG/JPG/WEBP/BMP/GIF path shown on stream when excluded windows are active.
    #[serde(default)]
    pub media_path: String,
}

impl Default for PrivacyShieldConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            allowed_sources: vec!["VALORANT".to_owned()],
            media_path: String::new(),
        }
    }
}

impl PrivacyShieldConfig {
    /// Migrates legacy single-string `privacy_shield_game` configs seamlessly into `allowed_sources`.
    pub fn from_saved(
        enabled: bool,
        legacy_game: &str,
        saved_list: Vec<String>,
        media_path: String,
    ) -> Self {
        let mut cfg = Self {
            enabled,
            allowed_sources: Vec::new(),
            media_path: media_path.trim().to_owned(),
        };
        for item in saved_list {
            cfg.add_source(&item);
        }
        if cfg.allowed_sources.is_empty() && !legacy_game.trim().is_empty() {
            cfg.add_source(legacy_game);
        }
        if cfg.allowed_sources.is_empty() {
            cfg.allowed_sources.push("VALORANT".to_owned());
        }
        cfg
    }

    /// Adds a window title / app name to the allow-list (trimmed, case-insensitive dedup).
    pub fn add_source(&mut self, title: &str) -> bool {
        let clean = title.trim();
        if clean.is_empty() || self.contains(clean) {
            return false;
        }
        self.allowed_sources.push(clean.to_owned());
        true
    }

    pub fn remove_source(&mut self, index: usize) -> Option<String> {
        if index < self.allowed_sources.len() {
            Some(self.allowed_sources.remove(index))
        } else {
            None
        }
    }

    pub fn contains(&self, title: &str) -> bool {
        let needle = title.trim();
        !needle.is_empty()
            && self
                .allowed_sources
                .iter()
                .any(|s| s.eq_ignore_ascii_case(needle))
    }

    /// Short top-bar badge label (zero emojis, zero arrows).
    pub fn badge_label(&self) -> String {
        if !self.enabled {
            "Privacy".to_owned()
        } else if self.allowed_sources.is_empty() {
            "Privacy: Shield".to_owned()
        } else {
            format!("Privacy ({})", self.allowed_sources.len())
        }
    }
}

/// Decodes a custom Privacy Shield image (PNG/JPG/WEBP/BMP -> 1 frame) or animated GIF (up to 48
/// frames, capped cleanly at 960x540 for zero VRAM/CPU bloat) for instant hardware VPE display.
pub fn load_privacy_media_frames(path: &Path) -> Result<Vec<GpuPrivacyFrame>, String> {
    if !path.is_file() {
        return Err(format!("privacy media file not found: {}", path.display()));
    }
    let is_gif = path
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("gif"));

    if is_gif {
        let file = File::open(path).map_err(|e| format!("open GIF: {e}"))?;
        let decoder = GifDecoder::new(BufReader::new(file)).map_err(|e| format!("decode GIF: {e}"))?;
        let raw_frames: Vec<_> = decoder
            .into_frames()
            .take(96)
            .filter_map(Result::ok)
            .collect();
        if raw_frames.is_empty() {
            return Err("GIF contained no readable frames".to_owned());
        }
        // Thin very long GIFs cleanly to <=48 VRAM frames while keeping smooth timing
        let stride = raw_frames.len().div_ceil(48).max(1);
        let mut out = Vec::with_capacity(raw_frames.len().min(48));
        for frame in raw_frames.into_iter().step_by(stride).take(48) {
            let (numer, denom) = frame.delay().numer_denom_ms();
            let base_ms = if denom == 0 { 80 } else { numer / denom.max(1) };
            let delay_ms = (base_ms.max(33) * stride as u32).clamp(33, 2000);
            let rgba_img = frame.into_buffer();
            let (w, h) = rgba_img.dimensions();
            let final_img = if w > 960 || h > 540 {
                let scale = (960.0 / w as f32).min(540.0 / h as f32);
                let nw = ((w as f32 * scale).round() as u32).max(2);
                let nh = ((h as f32 * scale).round() as u32).max(2);
                image::imageops::resize(&rgba_img, nw, nh, FilterType::Triangle)
            } else {
                rgba_img
            };
            let (fw, fh) = final_img.dimensions();
            out.push(GpuPrivacyFrame {
                width: fw,
                height: fh,
                rgba: final_img.into_raw(),
                delay_ms,
            });
        }
        return Ok(out);
    }

    let img = image::open(path).map_err(|e| format!("open image: {e}"))?;
    let resized = if img.width() > 1920 || img.height() > 1080 {
        img.resize(1920, 1080, FilterType::Triangle)
    } else {
        img
    };
    let rgba = resized.to_rgba8();
    let (w, h) = rgba.dimensions();
    Ok(vec![GpuPrivacyFrame {
        width: w,
        height: h,
        rgba: rgba.into_raw(),
        delay_ms: 1000,
    }])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supports_multiple_allowed_sources_with_dedup_and_removal() {
        let mut cfg = PrivacyShieldConfig::default();
        assert_eq!(cfg.allowed_sources, vec!["VALORANT"]);
        assert!(!cfg.add_source("  valorant  "));
        assert!(cfg.add_source("Discord"));
        assert_eq!(cfg.allowed_sources, vec!["VALORANT", "Discord"]);
        cfg.enabled = true;
        assert_eq!(cfg.badge_label(), "Privacy (2)");

        assert_eq!(cfg.remove_source(0), Some("VALORANT".to_owned()));
        assert_eq!(cfg.allowed_sources, vec!["Discord"]);
        assert_eq!(cfg.badge_label(), "Privacy (1)");
    }

    #[test]
    fn migrates_legacy_single_game_setting_cleanly() {
        let cfg =
            PrivacyShieldConfig::from_saved(true, "Counter-Strike 2", Vec::new(), String::new());
        assert!(cfg.enabled);
        assert_eq!(cfg.allowed_sources, vec!["Counter-Strike 2"]);
    }

    #[test]
    fn loads_custom_static_png_for_privacy_shield() {
        let tmp = std::env::temp_dir().join("vantacast_test_privacy_card.png");
        let img = image::RgbaImage::from_pixel(64, 36, image::Rgba([24, 24, 28, 255]));
        img.save(&tmp).expect("write test png");
        let frames = load_privacy_media_frames(&tmp).expect("decode privacy png");
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(frames.len(), 1);
        assert_eq!((frames[0].width, frames[0].height), (64, 36));
        assert_eq!(frames[0].rgba.len(), 64 * 36 * 4);
    }
}
