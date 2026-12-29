//! Local MP4 recording, Save Last 30s clips, and multi-stream RTMP/RTMPS fan-out for RustCast.

pub mod recorder;
pub mod replay;
pub mod rtmp;

pub use recorder::{RecordingSession, RecordingStats};
pub use replay::{EncodedReplayRing, ReplayPacket, make_timestamped_mp4_path};
pub use rtmp::{
    GpuDirectSceneState, MultiStreamSession, MultiStreamStats, PRIVATE_TEST_INGEST_URL,
    ParsedRtmpEndpoint, StreamPlatform, StreamTarget, TargetState, TargetTelemetry,
    compute_vpe_rects, parse_rtmp_url,
};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum OutputError {
    #[error("encoder error: {0}")]
    Encode(String),

    #[error("worker thread error: {0}")]
    Thread(String),

    #[error("RTMP error: {0}")]
    Rtmp(String),
}
