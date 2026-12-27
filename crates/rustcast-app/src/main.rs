use rustcast_core::VideoFrame;
use std::time::Instant;

fn main() {
    tracing_subscriber::fmt::init();

    let test_frame = VideoFrame {
        width: 1920,
        height: 1080,
        rgba: vec![0; VideoFrame::expected_len(1920, 1080)],
        captured_at: Instant::now(),
    };

    tracing::info!(
        width = test_frame.width,
        height = test_frame.height,
        valid = test_frame.is_valid(),
        "RustCast starter workspace initialized"
    );
}
