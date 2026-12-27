//! Single-slot latest-frame mailbox so capture never builds a laggy queue.

use crate::VideoFrame;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

struct MailboxInner {
    latest: Mutex<Option<VideoFrame>>,
    dropped: AtomicU64,
    preview_paused: AtomicBool,
}

/// Factory for creating a matched single-slot producer/consumer pair.
pub struct LatestFrameMailbox;

/// Producer handle held by the capture thread.
#[derive(Clone)]
pub struct FrameProducer {
    inner: Arc<MailboxInner>,
}

/// Consumer handle held by the UI or downstream pipeline.
#[derive(Clone)]
pub struct FrameConsumer {
    inner: Arc<MailboxInner>,
}

impl LatestFrameMailbox {
    #[allow(clippy::new_ret_no_self)]
    pub fn new() -> (FrameProducer, FrameConsumer) {
        let inner = Arc::new(MailboxInner {
            latest: Mutex::new(None),
            dropped: AtomicU64::new(0),
            preview_paused: AtomicBool::new(false),
        });
        (
            FrameProducer {
                inner: Arc::clone(&inner),
            },
            FrameConsumer { inner },
        )
    }
}

impl FrameProducer {
    /// Publishes a validated frame into the single slot.
    ///
    /// Returns `false` and leaves the existing frame untouched if `frame` is invalid.
    /// If an unread frame was already waiting, it is overwritten and `dropped_count` increments.
    pub fn publish(&self, frame: VideoFrame) -> bool {
        if !frame.is_valid() {
            return false;
        }
        let mut slot = self.inner.latest.lock().unwrap_or_else(|e| e.into_inner());
        if slot.replace(frame).is_some() {
            self.inner.dropped.fetch_add(1, Ordering::Relaxed);
        }
        true
    }

    /// Returns true when Gaming Mode has paused preview uploads.
    pub fn is_preview_paused(&self) -> bool {
        self.inner.preview_paused.load(Ordering::Acquire)
    }
}

impl FrameConsumer {
    /// Takes the newest available frame, leaving the slot empty.
    pub fn take_latest(&self) -> Option<VideoFrame> {
        let mut slot = self.inner.latest.lock().unwrap_or_else(|e| e.into_inner());
        slot.take()
    }

    /// Total frames overwritten before being consumed.
    pub fn dropped_count(&self) -> u64 {
        self.inner.dropped.load(Ordering::Relaxed)
    }

    /// Toggles Gaming Mode preview pause (stops preview work to guarantee 0% UI GPU overhead).
    pub fn set_preview_paused(&self, paused: bool) {
        self.inner.preview_paused.store(paused, Ordering::Release);
        if paused {
            let mut slot = self.inner.latest.lock().unwrap_or_else(|e| e.into_inner());
            slot.take();
        }
    }

    /// Returns true when Gaming Mode preview pause is active.
    pub fn is_preview_paused(&self) -> bool {
        self.inner.preview_paused.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn make_frame(marker: u8) -> VideoFrame {
        VideoFrame {
            width: 2,
            height: 2,
            rgba: vec![marker; 16],
            captured_at: Instant::now(),
        }
    }

    #[test]
    fn empty_mailbox_returns_none() {
        let (_tx, rx) = LatestFrameMailbox::new();
        assert!(rx.take_latest().is_none());
        assert_eq!(rx.dropped_count(), 0);
    }

    #[test]
    fn publishing_three_frames_keeps_only_newest_and_counts_two_drops() {
        let (tx, rx) = LatestFrameMailbox::new();
        assert!(tx.publish(make_frame(1)));
        assert!(tx.publish(make_frame(2)));
        assert!(tx.publish(make_frame(3)));

        assert_eq!(rx.dropped_count(), 2);
        let latest = rx.take_latest().expect("expected newest frame");
        assert_eq!(latest.rgba[0], 3);
        assert!(rx.take_latest().is_none());
    }

    #[test]
    fn invalid_frames_are_rejected_without_overwriting_valid_frame() {
        let (tx, rx) = LatestFrameMailbox::new();
        assert!(tx.publish(make_frame(7)));

        let bad = VideoFrame {
            width: 4,
            height: 4,
            rgba: vec![1, 2, 3],
            captured_at: Instant::now(),
        };
        assert!(!tx.publish(bad));
        assert_eq!(rx.dropped_count(), 0);

        let kept = rx.take_latest().expect("valid frame should remain");
        assert_eq!(kept.rgba[0], 7);
    }

    #[test]
    fn preview_pause_flag_syncs_between_consumer_and_producer() {
        let (tx, rx) = LatestFrameMailbox::new();
        assert!(!tx.is_preview_paused());
        rx.set_preview_paused(true);
        assert!(tx.is_preview_paused());
        assert!(rx.is_preview_paused());
        rx.set_preview_paused(false);
        assert!(!tx.is_preview_paused());
    }
}
