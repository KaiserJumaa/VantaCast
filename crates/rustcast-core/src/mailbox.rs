//! Single-slot latest-frame mailbox with zero-allocation buffer recycling
//! so capture never builds a laggy queue or triggers per-frame heap churn.

use crate::VideoFrame;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Zero-copy GPU-Direct capture descriptor pointing to a DXGI shared `ID3D11Texture2D` in VRAM.
#[derive(Debug, Clone, Copy)]
pub struct GpuSharedFrame {
    /// Raw Win32 DXGI shared `HANDLE` (`IDXGIResource::GetSharedHandle`).
    pub shared_handle: isize,
    pub width: u32,
    pub height: u32,
    /// Monotonic frame sequence number incremented on every new GPU copy.
    pub seq: u64,
    pub captured_at: Instant,
}

struct MailboxInner {
    latest: Mutex<Option<VideoFrame>>,
    recycled_buffers: Mutex<Vec<Vec<u8>>>,
    latest_gpu: Mutex<Option<GpuSharedFrame>>,
    gpu_ready_cv: Condvar,
    gpu_direct_consumers: AtomicU32,
    dropped: AtomicU64,
    preview_paused: AtomicBool,
    /// Minimum capture interval in milliseconds (e.g. 15ms for 60 FPS, 32ms for 30 FPS).
    min_interval_ms: AtomicU32,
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
            recycled_buffers: Mutex::new(Vec::with_capacity(2)),
            latest_gpu: Mutex::new(None),
            gpu_ready_cv: Condvar::new(),
            gpu_direct_consumers: AtomicU32::new(0),
            dropped: AtomicU64::new(0),
            preview_paused: AtomicBool::new(false),
            min_interval_ms: AtomicU32::new(15),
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
    /// Takes a previously recycled pixel buffer to avoid 8 MB heap allocations every frame.
    pub fn take_recycled_buffer(&self) -> Vec<u8> {
        let mut pool = self
            .inner
            .recycled_buffers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut buf = pool.pop().unwrap_or_default();
        buf.clear();
        buf
    }

    /// Publishes a validated frame into the single slot.
    ///
    /// Returns `false` and leaves the existing frame untouched if `frame` is invalid.
    /// If an unread frame was already waiting, it is overwritten, its buffer is recycled,
    /// and `dropped_count` increments.
    pub fn publish(&self, frame: VideoFrame) -> bool {
        if !frame.is_valid() {
            return false;
        }
        let displaced = {
            let mut slot = self.inner.latest.lock().unwrap_or_else(|e| e.into_inner());
            slot.replace(frame)
        };
        if let Some(mut old_frame) = displaced {
            self.inner.dropped.fetch_add(1, Ordering::Relaxed);
            old_frame.rgba.clear();
            let mut pool = self
                .inner
                .recycled_buffers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if pool.len() < 2 {
                pool.push(old_frame.rgba);
            }
        }
        true
    }

    /// Returns true when Gaming Mode has paused CPU/preview uploads.
    pub fn is_preview_paused(&self) -> bool {
        self.inner.preview_paused.load(Ordering::Acquire)
    }

    /// Returns true when at least one zero-copy GPU-Direct consumer (e.g. NVENC stream) is attached.
    pub fn is_gpu_direct_active(&self) -> bool {
        self.inner.gpu_direct_consumers.load(Ordering::Acquire) > 0
    }

    /// Publishes a newly flushed DXGI shared texture handle in VRAM and wakes GPU-Direct encoders immediately.
    pub fn publish_gpu_shared(&self, frame: GpuSharedFrame) {
        let mut slot = self
            .inner
            .latest_gpu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *slot = Some(frame);
        self.inner.gpu_ready_cv.notify_all();
    }

    /// Minimum milliseconds between GPU copies (e.g. 15ms for 60 FPS, 32ms for 30 FPS).
    pub fn min_interval_ms(&self) -> u32 {
        self.inner.min_interval_ms.load(Ordering::Relaxed)
    }
}

impl FrameConsumer {
    /// Returns `true` if both consumers point to the exact same underlying frame mailbox.
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Takes the newest available frame, leaving the slot empty.
    pub fn take_latest(&self) -> Option<VideoFrame> {
        let mut slot = self.inner.latest.lock().unwrap_or_else(|e| e.into_inner());
        slot.take()
    }

    /// Returns a consumed pixel buffer to the producer for reuse on the next frame.
    pub fn recycle_buffer(&self, mut buf: Vec<u8>) {
        buf.clear();
        let mut pool = self
            .inner
            .recycled_buffers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if pool.len() < 2 {
            pool.push(buf);
        }
    }

    /// Total frames overwritten before being consumed.
    pub fn dropped_count(&self) -> u64 {
        self.inner.dropped.load(Ordering::Relaxed)
    }

    /// Toggles Gaming Mode preview pause (stops preview work to guarantee 0% UI GPU overhead).
    pub fn set_preview_paused(&self, paused: bool) {
        self.inner.preview_paused.store(paused, Ordering::Release);
        if paused {
            let displaced = {
                let mut slot = self.inner.latest.lock().unwrap_or_else(|e| e.into_inner());
                slot.take()
            };
            if let Some(frame) = displaced {
                self.recycle_buffer(frame.rgba);
            }
        }
    }

    /// Returns true when Gaming Mode preview pause is active.
    pub fn is_preview_paused(&self) -> bool {
        self.inner.preview_paused.load(Ordering::Acquire)
    }

    /// Sets the target minimum capture interval in milliseconds so 30 FPS halves GPU traffic.
    pub fn set_min_interval_ms(&self, ms: u32) {
        self.inner
            .min_interval_ms
            .store(ms.clamp(8, 250), Ordering::Relaxed);
    }

    /// Increments the active zero-copy GPU-Direct consumer count (e.g. when a live stream starts).
    pub fn register_gpu_direct_consumer(&self) {
        self.inner
            .gpu_direct_consumers
            .fetch_add(1, Ordering::AcqRel);
    }

    /// Decrements the active zero-copy GPU-Direct consumer count.
    pub fn unregister_gpu_direct_consumer(&self) {
        let _ = self
            .inner
            .gpu_direct_consumers
            .try_update(Ordering::AcqRel, Ordering::Acquire, |v| Some(v.saturating_sub(1)));
        self.inner.gpu_ready_cv.notify_all();
    }

    /// Wakes any sleeping GPU-Direct encoder threads immediately (e.g. during shutdown).
    pub fn wake_gpu_waiters(&self) {
        self.inner.gpu_ready_cv.notify_all();
    }

    /// Returns the newest GPU shared texture descriptor without blocking.
    pub fn latest_gpu_frame(&self) -> Option<GpuSharedFrame> {
        *self
            .inner
            .latest_gpu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Blocks up to `timeout` until a GPU shared frame with `seq > last_seq` arrives (sub-0.1 ms wakeup).
    pub fn wait_next_gpu_frame(&self, last_seq: u64, timeout: Duration) -> Option<GpuSharedFrame> {
        let guard = self
            .inner
            .latest_gpu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(f) = *guard
            && f.seq > last_seq
        {
            return Some(f);
        }
        let (guard, _) = self
            .inner
            .gpu_ready_cv
            .wait_timeout(guard, timeout)
            .unwrap_or_else(|e| e.into_inner());
        (*guard).filter(|f| f.seq > last_seq)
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

    #[test]
    fn recycled_buffer_reuses_allocation_capacity() {
        let (tx, rx) = LatestFrameMailbox::new();
        let buf = Vec::with_capacity(4096);
        let expected_ptr = buf.as_ptr();
        rx.recycle_buffer(buf);

        let reused = tx.take_recycled_buffer();
        assert_eq!(reused.capacity(), 4096);
        assert_eq!(reused.as_ptr(), expected_ptr);
        assert!(reused.is_empty());
    }

    #[test]
    fn pause_recycles_pending_buffer_and_two_slot_pool_avoids_reallocs() {
        let (tx, rx) = LatestFrameMailbox::new();
        let mut f1 = make_frame(1);
        f1.rgba.reserve(4096);
        let p1 = f1.rgba.as_ptr();
        let mut f2 = make_frame(2);
        f2.rgba.reserve(4096);
        let p2 = f2.rgba.as_ptr();

        assert!(tx.publish(f1));
        assert!(tx.publish(f2)); // displaces f1 into pool slot 0
        rx.set_preview_paused(true); // recycles f2 into pool slot 1

        let b_a = tx.take_recycled_buffer();
        let b_b = tx.take_recycled_buffer();
        assert!(
            (b_a.as_ptr() == p1 && b_b.as_ptr() == p2)
                || (b_a.as_ptr() == p2 && b_b.as_ptr() == p1),
            "both displaced buffers must be recycled without reallocation"
        );
    }
}
