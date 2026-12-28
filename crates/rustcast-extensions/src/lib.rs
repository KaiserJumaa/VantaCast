//! Universal Web Extension / OBS Browser Source URL importer for RustCast.
//!
//! Lets you import & connect ANY existing web tracker or overlay URL (Valorant Tracker /
//! Tracker.gg, StreamElements, Streamlabs, Pulsoid, Spotify Now Playing, custom widgets)
//! onto the RustCast `wgpu` canvas with true transparent PNG alpha and ZERO bundled Chromium bloat.

pub mod web_overlay;

pub use web_overlay::{
    WebOverlayFrame, WebOverlayWorker, find_system_edge_exe, launch_live_overlay_window,
    validate_overlay_url,
};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ExtensionError {
    #[error("invalid URL: {0}")]
    InvalidUrl(String),

    #[error("renderer error: {0}")]
    Render(String),
}
