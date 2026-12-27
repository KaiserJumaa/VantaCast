//! Rolling-window FPS and capture-to-display latency tracker.

use std::collections::VecDeque;
use std::time::Instant;

/// Tracks rolling FPS and average capture-to-display latency with bounded memory.
#[derive(Debug, Clone)]
pub struct PipelineMetrics {
    window_size: usize,
    timestamps: VecDeque<Instant>,
    latencies_ms: VecDeque<f64>,
}

impl PipelineMetrics {
    pub fn new(window_size: usize) -> Self {
        let cap = window_size.max(2);
        Self {
            window_size: cap,
            timestamps: VecDeque::with_capacity(cap),
            latencies_ms: VecDeque::with_capacity(cap),
        }
    }

    pub fn record_frame(&mut self, capture_to_display_ms: f64) {
        self.record_frame_at(Instant::now(), capture_to_display_ms);
    }

    pub fn record_frame_at(&mut self, now: Instant, capture_to_display_ms: f64) {
        if self.timestamps.len() == self.window_size {
            self.timestamps.pop_front();
        }
        if self.latencies_ms.len() == self.window_size {
            self.latencies_ms.pop_front();
        }
        self.timestamps.push_back(now);
        self.latencies_ms.push_back(capture_to_display_ms.max(0.0));
    }

    pub fn fps(&self) -> f64 {
        if self.timestamps.len() < 2 {
            return 0.0;
        }
        let first = *self.timestamps.front().unwrap();
        let last = *self.timestamps.back().unwrap();
        let elapsed = last.saturating_duration_since(first).as_secs_f64();
        if elapsed <= 0.0 {
            return 0.0;
        }
        (self.timestamps.len() - 1) as f64 / elapsed
    }

    pub fn avg_latency_ms(&self) -> f64 {
        if self.latencies_ms.is_empty() {
            return 0.0;
        }
        let sum: f64 = self.latencies_ms.iter().sum();
        sum / self.latencies_ms.len() as f64
    }

    pub fn reset(&mut self) {
        self.timestamps.clear();
        self.latencies_ms.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn empty_metrics_reports_zero_fps_and_latency() {
        let m = PipelineMetrics::new(60);
        assert_eq!(m.fps(), 0.0);
        assert_eq!(m.avg_latency_ms(), 0.0);
    }

    #[test]
    fn rolling_window_computes_accurate_fps_and_average_latency() {
        let mut m = PipelineMetrics::new(5);
        let t0 = Instant::now();
        // 5 frames spaced 20ms apart => 50 FPS, latencies: 2, 4, 6, 8, 10 => avg 6.0ms
        for i in 0..5u64 {
            let ts = t0 + Duration::from_millis(i * 20);
            m.record_frame_at(ts, ((i + 1) * 2) as f64);
        }

        assert!((m.fps() - 50.0).abs() < 0.5, "got fps {}", m.fps());
        assert!(
            (m.avg_latency_ms() - 6.0).abs() < 0.01,
            "got latency {}",
            m.avg_latency_ms()
        );
    }

    #[test]
    fn rolling_window_evicts_old_samples() {
        let mut m = PipelineMetrics::new(3);
        let t0 = Instant::now();
        m.record_frame_at(t0, 100.0);
        m.record_frame_at(t0 + Duration::from_millis(16), 2.0);
        m.record_frame_at(t0 + Duration::from_millis(32), 4.0);
        m.record_frame_at(t0 + Duration::from_millis(48), 6.0);

        // Old 100ms sample evicted; remaining are 2, 4, 6 => avg 4.0ms
        assert!(
            (m.avg_latency_ms() - 4.0).abs() < 0.01,
            "got latency {}",
            m.avg_latency_ms()
        );
    }
}
