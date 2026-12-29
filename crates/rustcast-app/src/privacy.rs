//! Multi-source Privacy Shield allow-list model.
//!
//! Lets the streamer pick 1, 2, or N allowed windows/games (just like adding sources),
//! while automatically hiding every excluded window (Chrome tabs, DMs, desktop) on stream
//! whenever Primary Display DXGI capture is active.

use serde::{Deserialize, Serialize};

/// Persisted multi-source Privacy Shield allow-list configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrivacyShieldConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub allowed_sources: Vec<String>,
}

impl Default for PrivacyShieldConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            allowed_sources: vec!["VALORANT".to_owned()],
        }
    }
}

impl PrivacyShieldConfig {
    /// Migrates legacy single-string `privacy_shield_game` configs seamlessly into `allowed_sources`.
    pub fn from_saved(enabled: bool, legacy_game: &str, saved_list: Vec<String>) -> Self {
        let mut cfg = Self {
            enabled,
            allowed_sources: Vec::new(),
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
        let cfg = PrivacyShieldConfig::from_saved(true, "Counter-Strike 2", Vec::new());
        assert!(cfg.enabled);
        assert_eq!(cfg.allowed_sources, vec!["Counter-Strike 2"]);
    }
}
