//! Bounded sliding-window replay ring buffer + timestamped clip filename helpers.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// A single timestamped compressed packet stored inside [`EncodedReplayRing`].
#[derive(Debug, Clone)]
pub struct ReplayPacket {
    pub pts_us: u64,
    pub is_keyframe: bool,
    pub payload: Vec<u8>,
}

/// Rolling keyframe-aligned replay buffer that keeps at most `max_duration_us` of packets in RAM.
#[derive(Debug)]
pub struct EncodedReplayRing {
    max_duration_us: u64,
    packets: VecDeque<ReplayPacket>,
    total_bytes: usize,
}

impl EncodedReplayRing {
    pub fn new(max_duration_secs: u64) -> Self {
        Self {
            max_duration_us: max_duration_secs.max(1).saturating_mul(1_000_000),
            packets: VecDeque::new(),
            total_bytes: 0,
        }
    }

    pub fn push(&mut self, pkt: ReplayPacket) {
        let newest_pts = pkt.pts_us;
        self.total_bytes += pkt.payload.len();
        self.packets.push_back(pkt);

        // Evict oldest GOPs once the span exceeds max_duration_us, keeping the front aligned on a keyframe
        // whenever a newer keyframe still covers at least max_duration_us.
        while self.packets.len() > 1 {
            let front_pts = self.packets.front().unwrap().pts_us;
            if newest_pts.saturating_sub(front_pts) <= self.max_duration_us {
                break;
            }
            // Look ahead for the next keyframe index > 0
            let next_kf = self
                .packets
                .iter()
                .enumerate()
                .skip(1)
                .find(|(_, p)| p.is_keyframe)
                .map(|(i, p)| (i, p.pts_us));

            match next_kf {
                Some((kf_idx, kf_pts))
                    if newest_pts.saturating_sub(kf_pts) >= self.max_duration_us =>
                {
                    for _ in 0..kf_idx {
                        if let Some(old) = self.packets.pop_front() {
                            self.total_bytes = self.total_bytes.saturating_sub(old.payload.len());
                        }
                    }
                }
                _ => break,
            }
        }
    }

    pub fn len(&self) -> usize {
        self.packets.len()
    }

    pub fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn snapshot(&self) -> Vec<ReplayPacket> {
        self.packets.iter().cloned().collect()
    }
}

/// Builds a clean, collision-free `.mp4` path under `dir` (e.g. `rustcast_1798400000.mp4`).
pub fn make_timestamped_mp4_path(dir: &Path, prefix: &str) -> PathBuf {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut candidate = dir.join(format!("{}_{}.mp4", prefix, secs));
    let mut suffix = 1u32;
    while candidate.exists() {
        candidate = dir.join(format!("{}_{}_{}.mp4", prefix, secs, suffix));
        suffix += 1;
    }
    candidate
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_ring_evicts_old_gops_while_keeping_keyframe_alignment() {
        let mut ring = EncodedReplayRing::new(5); // 5 second window
        // Push 10 seconds of 1-second GOPs (keyframe on every even second)
        for sec in 0..10u64 {
            ring.push(ReplayPacket {
                pts_us: sec * 1_000_000,
                is_keyframe: true,
                payload: vec![sec as u8; 100],
            });
            ring.push(ReplayPacket {
                pts_us: sec * 1_000_000 + 500_000,
                is_keyframe: false,
                payload: vec![sec as u8; 50],
            });
        }

        let snap = ring.snapshot();
        assert!(!snap.is_empty());
        assert!(snap[0].is_keyframe, "replay snapshot must start on a keyframe");
        let span = snap.last().unwrap().pts_us - snap[0].pts_us;
        assert!((5_000_000..=6_000_000).contains(&span), "got span {} us", span);
    }

    #[test]
    fn make_timestamped_mp4_path_uses_prefix_and_mp4_extension() {
        let p = make_timestamped_mp4_path(Path::new("D:\\Projects\\rustcast\\recordings"), "replay");
        assert_eq!(p.extension().and_then(|s| s.to_str()), Some("mp4"));
        let name = p.file_name().and_then(|s| s.to_str()).unwrap();
        assert!(name.starts_with("replay_"));
    }
}
