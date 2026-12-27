//! Local MP4 recording and Instant Replay Buffer orchestration for RustCast.

pub mod recorder;
pub mod replay;

pub use recorder::{RecordingSession, RecordingStats};
pub use replay::{EncodedReplayRing, ReplayPacket, make_timestamped_mp4_path};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum OutputError {
    #[error("encoder error: {0}")]
    Encode(String),

    #[error("worker thread error: {0}")]
    Thread(String),
}
