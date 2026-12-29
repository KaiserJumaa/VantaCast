//! Non-blocking background hardware MP4 recording session (video + synchronized mixed audio).

use crate::OutputError;
use rustcast_core::MixedAudioPacket;
use rustcast_encode::{
    Mp4EncoderConfig, Mp4HardwareWriter, f32_pcm_to_i16_le, rgba_to_nv12,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

struct VideoJob {
    width: u32,
    height: u32,
    pts_us: u64,
    is_nv12: bool,
    pixels: Vec<u8>,
}

/// Live atomic telemetry for an active hardware recording session.
#[derive(Debug, Clone, Copy)]
pub struct RecordingStats {
    pub video_frames: u64,
    pub dropped_frames: u64,
    pub avg_encode_ms: f32,
    pub elapsed_secs: f32,
}

/// Background hardware-accelerated MP4 recorder (`NVENC` / `AMD AMF` / `Intel QuickSync` + AAC).
pub struct RecordingSession {
    output_path: PathBuf,
    started_at: Instant,
    video_tx: Option<SyncSender<VideoJob>>,
    /// Recycled RGBA frame pool returned by the recorder worker -> 0 heap allocs/sec at 1080p60!
    recycle_rx: Receiver<Vec<u8>>,
    recycle_tx: SyncSender<Vec<u8>>,
    stop_flag: Arc<AtomicBool>,
    video_frames: Arc<AtomicU64>,
    dropped_frames: Arc<AtomicU64>,
    avg_encode_ms_bits: Arc<AtomicU32>,
    worker: Option<JoinHandle<Result<(), OutputError>>>,
}

impl RecordingSession {
    /// Starts a new hardware-encoded `.mp4` recording writing to `output_path`.
    pub fn start(
        output_path: PathBuf,
        config: Mp4EncoderConfig,
        audio_rx: Option<Receiver<MixedAudioPacket>>,
    ) -> Result<Self, OutputError> {
        let (video_tx, video_rx) = mpsc::sync_channel::<VideoJob>(4);
        let (recycle_tx, recycle_rx) = mpsc::sync_channel::<Vec<u8>>(6);
        let recycle_bg = recycle_tx.clone();
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), OutputError>>(1);

        let stop_flag = Arc::new(AtomicBool::new(false));
        let video_frames = Arc::new(AtomicU64::new(0));
        let dropped_frames = Arc::new(AtomicU64::new(0));
        let avg_encode_ms_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));

        let path_bg = output_path.clone();
        let stop_bg = Arc::clone(&stop_flag);
        let vf_bg = Arc::clone(&video_frames);
        let enc_ms_bg = Arc::clone(&avg_encode_ms_bits);

        let worker = thread::Builder::new()
            .name("rustcast-mp4-recorder".to_owned())
            .spawn(move || {
                let mut writer = match Mp4HardwareWriter::create(&path_bg, config) {
                    Ok(w) => {
                        let _ = init_tx.send(Ok(()));
                        w
                    }
                    Err(e) => {
                        let err = OutputError::Encode(e.to_string());
                        let _ = init_tx.send(Err(err));
                        return Ok(());
                    }
                };

                let frame_dur_us = 1_000_000u64 / (config.fps.max(1) as u64);
                let mut nv12_buf = Vec::new();
                let mut pcm_buf = Vec::new();
                let mut ema_ms = 0.0f32;

                loop {
                    // Drain any waiting mixed 48 kHz audio packets first
                    if let Some(rx) = &audio_rx {
                        while let Ok(pkt) = rx.try_recv() {
                            f32_pcm_to_i16_le(&pkt.samples, &mut pcm_buf);
                            let frames = pkt.samples.len() / (pkt.channels.max(1) as usize);
                            let dur_us = ((frames as u64) * 1_000_000) / (pkt.sample_rate.max(1) as u64);
                            if let Err(e) = writer.write_audio_pcm_i16(&pcm_buf, pkt.pts_us, dur_us) {
                                tracing::warn!(%e, "Audio write warning");
                            }
                        }
                    }

                    match video_rx.recv_timeout(Duration::from_millis(12)) {
                        Ok(mut job) => {
                            if job.width == config.width && job.height == config.height {
                                let t0 = Instant::now();
                                let wrote_ok = if job.is_nv12 {
                                    let r = writer.write_video_nv12(
                                        &job.pixels,
                                        job.pts_us,
                                        frame_dur_us,
                                    );
                                    job.pixels.clear();
                                    let _ = recycle_bg.try_send(job.pixels);
                                    r.is_ok()
                                } else {
                                    let conv_res = rgba_to_nv12(
                                        &job.pixels,
                                        job.width,
                                        job.height,
                                        &mut nv12_buf,
                                    );
                                    job.pixels.clear();
                                    let _ = recycle_bg.try_send(job.pixels);
                                    conv_res.is_ok()
                                        && writer
                                            .write_video_nv12(&nv12_buf, job.pts_us, frame_dur_us)
                                            .is_ok()
                                };
                                if wrote_ok {
                                    let ms = t0.elapsed().as_secs_f32() * 1000.0;
                                    ema_ms = if ema_ms == 0.0 {
                                        ms
                                    } else {
                                        ema_ms * 0.85 + ms * 0.15
                                    };
                                    enc_ms_bg.store(ema_ms.to_bits(), Ordering::Relaxed);
                                    vf_bg.fetch_add(1, Ordering::Relaxed);
                                }
                            } else {
                                job.pixels.clear();
                                let _ = recycle_bg.try_send(job.pixels);
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if stop_bg.load(Ordering::Acquire) {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }

                // Final drain of remaining audio packets before finalizing MP4
                if let Some(rx) = &audio_rx {
                    while let Ok(pkt) = rx.try_recv() {
                        f32_pcm_to_i16_le(&pkt.samples, &mut pcm_buf);
                        let frames = pkt.samples.len() / (pkt.channels.max(1) as usize);
                        let dur_us = ((frames as u64) * 1_000_000) / (pkt.sample_rate.max(1) as u64);
                        let _ = writer.write_audio_pcm_i16(&pcm_buf, pkt.pts_us, dur_us);
                    }
                }

                writer
                    .finalize()
                    .map_err(|e| OutputError::Encode(e.to_string()))
            })
            .map_err(|e| OutputError::Thread(e.to_string()))?;

        // Wait for Media Foundation initialization confirmation before returning
        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                output_path,
                started_at: Instant::now(),
                video_tx: Some(video_tx),
                recycle_rx,
                recycle_tx,
                stop_flag,
                video_frames,
                dropped_frames,
                avg_encode_ms_bits,
                worker: Some(worker),
            }),
            Ok(Err(err)) => {
                let _ = worker.join();
                Err(err)
            }
            Err(_) => {
                let _ = worker.join();
                Err(OutputError::Thread(
                    "recorder thread exited before initializing".into(),
                ))
            }
        }
    }

    /// Enqueues a composited RGBA8 frame without ever blocking the caller.
    /// Drops the frame cleanly if the encoder queue is full.
    pub fn push_video_frame(&self, width: u32, height: u32, pts_us: u64, rgba: Vec<u8>) {
        self.push_job_internal(width, height, pts_us, rgba, false);
    }

    /// Zero-allocation RGBA slice enqueue.
    pub fn push_video_frame_slice(&self, width: u32, height: u32, pts_us: u64, rgba: &[u8]) {
        self.push_slice_internal(width, height, pts_us, rgba, false);
    }

    /// Zero-CPU-conversion GPU-NV12 fast path (0 `malloc`/sec, 0% CPU color conversion!).
    pub fn push_nv12_frame_slice(&self, width: u32, height: u32, pts_us: u64, nv12: &[u8]) {
        self.push_slice_internal(width, height, pts_us, nv12, true);
    }

    fn push_slice_internal(
        &self,
        width: u32,
        height: u32,
        pts_us: u64,
        data: &[u8],
        is_nv12: bool,
    ) {
        if self.video_tx.is_some() {
            let mut buf = self
                .recycle_rx
                .try_recv()
                .unwrap_or_else(|_| Vec::with_capacity(data.len()));
            buf.clear();
            buf.extend_from_slice(data);
            self.push_job_internal(width, height, pts_us, buf, is_nv12);
        }
    }

    fn push_job_internal(
        &self,
        width: u32,
        height: u32,
        pts_us: u64,
        pixels: Vec<u8>,
        is_nv12: bool,
    ) {
        if let Some(tx) = &self.video_tx {
            match tx.try_send(VideoJob {
                width,
                height,
                pts_us,
                is_nv12,
                pixels,
            }) {
                Ok(()) => {}
                Err(TrySendError::Full(mut dropped))
                | Err(TrySendError::Disconnected(mut dropped)) => {
                    dropped.pixels.clear();
                    let _ = self.recycle_tx.try_send(dropped.pixels);
                    self.dropped_frames.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    pub fn output_path(&self) -> &PathBuf {
        &self.output_path
    }

    pub fn stats(&self) -> RecordingStats {
        RecordingStats {
            video_frames: self.video_frames.load(Ordering::Relaxed),
            dropped_frames: self.dropped_frames.load(Ordering::Relaxed),
            avg_encode_ms: f32::from_bits(self.avg_encode_ms_bits.load(Ordering::Relaxed)),
            elapsed_secs: self.started_at.elapsed().as_secs_f32(),
        }
    }

    /// Stops recording, flushes hardware encoders, writes the final `.mp4` index, and returns the path.
    pub fn stop(mut self) -> Result<PathBuf, OutputError> {
        self.stop_flag.store(true, Ordering::Release);
        self.video_tx.take();
        if let Some(handle) = self.worker.take() {
            match handle.join() {
                Ok(Ok(())) => Ok(self.output_path.clone()),
                Ok(Err(e)) => Err(e),
                Err(_) => Err(OutputError::Thread("recorder thread panicked".into())),
            }
        } else {
            Ok(self.output_path.clone())
        }
    }
}

impl Drop for RecordingSession {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        self.video_tx.take();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recording_session_writes_real_mp4_on_background_thread() {
        let out = std::env::temp_dir().join("rustcast_session_test.mp4");
        let _ = std::fs::remove_file(&out);

        let cfg = Mp4EncoderConfig::high_quality(320, 180, 30);
        let session = RecordingSession::start(out.clone(), cfg, None)
            .expect("recording session should start");

        for i in 0..10u64 {
            let rgba = vec![40u8; 320 * 180 * 4];
            session.push_video_frame(320, 180, i * 33_333, rgba);
            thread::sleep(Duration::from_millis(5));
        }

        let saved = session.stop().expect("session finalize should succeed");
        let bytes = std::fs::read(&saved).expect("saved mp4 should exist");
        assert!(bytes.len() > 1024);
        assert_eq!(&bytes[4..8], b"ftyp");
        let _ = std::fs::remove_file(&saved);
    }
}
