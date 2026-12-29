//! Real-time Windows WASAPI audio capture, lock-free ring buffers, DSP, and multi-track mixing
//! (Desktop loopback + Microphone input) for RustCast.

pub mod dsp;
pub mod mixer;
pub mod sound_fx;

pub use dsp::{NoiseGate, db_to_linear, soft_clip_f32};
pub use mixer::{
    AudioMixer, MIXER_CHANNELS, MIXER_FRAME_COUNT, MIXER_PACKET_SAMPLES, MIXER_SAMPLE_RATE,
    mix_frame_buffers,
};
pub use sound_fx::{
    AlertSoundTone, decode_audio_file_to_48k_stereo, play_pcm_on_default_output,
    synthesize_default_chime,
};

use ringbuf::HeapProd;
use ringbuf::traits::Producer;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use thiserror::Error;
use wasapi::{DeviceEnumerator, DeviceState, Direction, SampleType, StreamMode, WaveFormat};

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("WASAPI initialization failed: {0}")]
    InitFailed(String),

    #[error("audio device enumeration failed: {0}")]
    EnumerationFailed(String),

    #[error("audio device not found: {0}")]
    DeviceNotFound(String),
}

/// Whether an audio track captures a playback device (loopback) or a microphone input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioDeviceKind {
    OutputLoopback,
    InputMic,
}

impl AudioDeviceKind {
    fn wasapi_direction(self) -> Direction {
        match self {
            Self::OutputLoopback => Direction::Render,
            Self::InputMic => Direction::Capture,
        }
    }
}

/// Metadata for an active Windows audio endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub kind: AudioDeviceKind,
    pub is_default: bool,
}

/// Computes normalized peak amplitude `[0.0, 1.0]` from interleaved f32 PCM samples.
pub fn compute_peak_f32(samples: &[f32]) -> f32 {
    let mut peak = 0.0f32;
    for &s in samples {
        let a = s.abs();
        if a > peak {
            peak = a;
        }
    }
    peak.min(1.0)
}

/// Computes peak amplitude directly from raw little-endian f32 PCM bytes without allocating.
pub fn compute_peak_from_le_f32_bytes(bytes: &[u8]) -> f32 {
    let (chunks, _) = bytes.as_chunks::<4>();
    let mut peak = 0.0f32;
    for &chunk in chunks {
        let a = f32::from_le_bytes(chunk).abs();
        if a.is_finite() && a > peak {
            peak = a;
        }
    }
    peak.min(1.0)
}

/// Converts a linear peak `[0.0, 1.0]` to a perceptual meter fraction `[0.0, 1.0]`
/// over a `-60 dB .. 0 dB` dynamic range (smooth OBS-style scale).
pub fn linear_to_meter_level(peak: f32) -> f32 {
    const FLOOR_DB: f32 = -60.0;
    let p = peak.clamp(0.0, 1.0);
    if p <= 0.0 {
        return 0.0;
    }
    let db = 20.0 * p.log10();
    if db <= FLOOR_DB {
        return 0.0;
    }
    ((db - FLOOR_DB) / -FLOOR_DB).clamp(0.0, 1.0)
}

/// Applies instant-attack, smooth-release ballistics so VU meters bounce naturally.
pub fn smooth_meter(current: f32, target: f32, dt_secs: f32) -> f32 {
    let target = target.clamp(0.0, 1.0);
    let current = current.clamp(0.0, 1.0);
    if target >= current {
        target
    } else {
        let decay = (-dt_secs.max(0.0) * 6.5).exp();
        (target + (current - target) * decay).clamp(0.0, 1.0)
    }
}

/// Lists all currently active Windows audio devices for the requested kind.
pub fn list_devices(kind: AudioDeviceKind) -> Result<Vec<AudioDeviceInfo>, AudioError> {
    let _ = wasapi::initialize_mta();
    let enumerator = DeviceEnumerator::new()
        .map_err(|e| AudioError::EnumerationFailed(e.to_string()))?;

    let direction = kind.wasapi_direction();
    let default_id = enumerator
        .get_default_device(direction)
        .ok()
        .and_then(|d| d.get_id().ok());

    let collection = enumerator
        .get_device_collection(direction)
        .map_err(|e| AudioError::EnumerationFailed(e.to_string()))?;

    let mut devices = Vec::new();
    for entry in &collection {
        let Ok(dev) = entry else { continue };
        if !matches!(dev.get_state(), Ok(DeviceState::Active)) {
            continue;
        }
        let Ok(id) = dev.get_id() else { continue };
        let name = dev
            .get_friendlyname()
            .unwrap_or_else(|_| "Audio Device".to_owned());
        let is_default = default_id.as_deref() == Some(id.as_str());
        devices.push(AudioDeviceInfo {
            id,
            name,
            kind,
            is_default,
        });
    }

    // Put the default device first so it's easy to spot.
    devices.sort_by_key(|d| !d.is_default);
    Ok(devices)
}

/// Background WASAPI stream that measures real-time lock-free audio peak levels.
pub struct AudioMeterStream {
    peak_bits: Arc<AtomicU32>,
    stop_flag: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
}

impl AudioMeterStream {
    /// Starts live WASAPI peak metering for `device_id` (or the default device if `None`).
    pub fn start(kind: AudioDeviceKind, device_id: Option<String>) -> Result<Self, AudioError> {
        let peak_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let peak_clone = Arc::clone(&peak_bits);
        let stop_clone = Arc::clone(&stop_flag);

        let thread_name = match kind {
            AudioDeviceKind::OutputLoopback => "rustcast-audio-out",
            AudioDeviceKind::InputMic => "rustcast-audio-mic",
        };

        let handle = thread::Builder::new()
            .name(thread_name.to_owned())
            .spawn(move || {
                if let Err(err) = run_meter_loop(kind, device_id.as_deref(), &peak_clone, &stop_clone)
                {
                    tracing::warn!(%err, ?kind, "Audio meter loop ended");
                }
                peak_clone.store(0.0f32.to_bits(), Ordering::Relaxed);
            })
            .map_err(|e| AudioError::InitFailed(e.to_string()))?;

        Ok(Self {
            peak_bits,
            stop_flag,
            join_handle: Some(handle),
        })
    }

    /// Reads the latest linear peak amplitude `[0.0, 1.0]` without blocking or locking.
    pub fn peak_linear(&self) -> f32 {
        f32::from_bits(self.peak_bits.load(Ordering::Relaxed))
    }

    /// Stops the background audio thread cleanly.
    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AudioMeterStream {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn run_meter_loop(
    kind: AudioDeviceKind,
    device_id: Option<&str>,
    peak_bits: &AtomicU32,
    stop_flag: &AtomicBool,
) -> Result<(), AudioError> {
    let _ = wasapi::initialize_mta();
    let enumerator =
        DeviceEnumerator::new().map_err(|e| AudioError::InitFailed(e.to_string()))?;

    let device = match device_id {
        Some(id) => enumerator
            .get_device(id)
            .map_err(|e| AudioError::DeviceNotFound(e.to_string()))?,
        None => enumerator
            .get_default_device(kind.wasapi_direction())
            .map_err(|e| AudioError::DeviceNotFound(e.to_string()))?,
    };

    let mut audio_client = device
        .get_iaudioclient()
        .map_err(|e| AudioError::InitFailed(e.to_string()))?;

    let desired_format = WaveFormat::new(32, 32, SampleType::Float, 48_000, 2, None);
    let block_align = desired_format.get_blockalign() as usize;
    let (def_time, _min_time) = audio_client
        .get_device_period()
        .map_err(|e| AudioError::InitFailed(e.to_string()))?;

    let mode = StreamMode::EventsShared {
        autoconvert: true,
        buffer_duration_hns: def_time,
    };

    // For Render devices, initializing with Direction::Capture automatically enables WASAPI loopback.
    audio_client
        .initialize_client(&desired_format, Direction::Capture, mode, None)
        .map_err(|e| AudioError::InitFailed(e.to_string()))?;

    let h_event = audio_client
        .set_get_eventhandle()
        .map_err(|e| AudioError::InitFailed(e.to_string()))?;

    let buffer_frames = audio_client
        .get_buffer_size()
        .map_err(|e| AudioError::InitFailed(e.to_string()))? as usize;

    let capture_client = audio_client
        .get_audiocaptureclient()
        .map_err(|e| AudioError::InitFailed(e.to_string()))?;

    let mut buf = vec![0u8; buffer_frames.max(2048) * block_align];

    audio_client
        .start_stream()
        .map_err(|e| AudioError::InitFailed(e.to_string()))?;

    while !stop_flag.load(Ordering::Acquire) {
        match h_event.wait_for_event(40) {
            Ok(()) => {
                let mut frame_peak = 0.0f32;
                loop {
                    let available = capture_client.get_next_packet_size().unwrap_or(None).unwrap_or(0);
                    if available == 0 {
                        break;
                    }
                    let needed_bytes = (available as usize) * block_align;
                    if needed_bytes > buf.len() {
                        buf.resize(needed_bytes, 0);
                    }
                    match capture_client.read_from_device(&mut buf[..needed_bytes]) {
                        Ok((frames_read, info)) => {
                            if frames_read == 0 {
                                break;
                            }
                            if !info.flags.silent {
                                let bytes_read = (frames_read as usize) * block_align;
                                let p = compute_peak_from_le_f32_bytes(&buf[..bytes_read]);
                                if p > frame_peak {
                                    frame_peak = p;
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
                peak_bits.store(frame_peak.to_bits(), Ordering::Relaxed);
            }
            Err(_) => {
                // Loopback fires no events during complete silence — smoothly drop meter to 0.
                peak_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
            }
        }
    }

    let _ = audio_client.stop_stream();
    Ok(())
}

/// Captures 48 kHz stereo f32 PCM samples from a WASAPI endpoint and pushes them
/// into a lock-free SPSC ring buffer with zero per-packet allocations.
pub(crate) fn run_capture_to_ring(
    kind: AudioDeviceKind,
    device_id: Option<&str>,
    mut prod: HeapProd<f32>,
    stop_flag: &AtomicBool,
) -> Result<(), AudioError> {
    let _ = wasapi::initialize_mta();
    let enumerator =
        DeviceEnumerator::new().map_err(|e| AudioError::InitFailed(e.to_string()))?;

    let device = match device_id {
        Some(id) => enumerator
            .get_device(id)
            .map_err(|e| AudioError::DeviceNotFound(e.to_string()))?,
        None => enumerator
            .get_default_device(kind.wasapi_direction())
            .map_err(|e| AudioError::DeviceNotFound(e.to_string()))?,
    };

    let mut audio_client = device
        .get_iaudioclient()
        .map_err(|e| AudioError::InitFailed(e.to_string()))?;

    let desired_format =
        WaveFormat::new(32, 32, SampleType::Float, MIXER_SAMPLE_RATE as usize, 2, None);
    let block_align = desired_format.get_blockalign() as usize;
    let (def_time, _min_time) = audio_client
        .get_device_period()
        .map_err(|e| AudioError::InitFailed(e.to_string()))?;

    let mode = StreamMode::EventsShared {
        autoconvert: true,
        buffer_duration_hns: def_time,
    };

    audio_client
        .initialize_client(&desired_format, Direction::Capture, mode, None)
        .map_err(|e| AudioError::InitFailed(e.to_string()))?;

    let h_event = audio_client
        .set_get_eventhandle()
        .map_err(|e| AudioError::InitFailed(e.to_string()))?;

    let buffer_frames = audio_client
        .get_buffer_size()
        .map_err(|e| AudioError::InitFailed(e.to_string()))? as usize;

    let capture_client = audio_client
        .get_audiocaptureclient()
        .map_err(|e| AudioError::InitFailed(e.to_string()))?;

    let mut raw_buf = vec![0u8; buffer_frames.max(2048) * block_align];
    let mut f32_buf = vec![0.0f32; buffer_frames.max(2048) * 2];

    audio_client
        .start_stream()
        .map_err(|e| AudioError::InitFailed(e.to_string()))?;

    while !stop_flag.load(Ordering::Acquire) {
        if h_event.wait_for_event(40).is_ok() {
            loop {
                let available = capture_client
                    .get_next_packet_size()
                    .unwrap_or(None)
                    .unwrap_or(0);
                if available == 0 {
                    break;
                }
                let needed_bytes = (available as usize) * block_align;
                if needed_bytes > raw_buf.len() {
                    raw_buf.resize(needed_bytes, 0);
                }
                match capture_client.read_from_device(&mut raw_buf[..needed_bytes]) {
                    Ok((frames_read, info)) => {
                        if frames_read == 0 {
                            break;
                        }
                        let sample_count = (frames_read as usize) * 2;
                        if sample_count > f32_buf.len() {
                            f32_buf.resize(sample_count, 0.0);
                        }
                        if info.flags.silent {
                            f32_buf[..sample_count].fill(0.0);
                        } else {
                            let bytes_read = (frames_read as usize) * block_align;
                            #[cfg(target_endian = "little")]
                            unsafe {
                                let copy_bytes = bytes_read.min(sample_count * 4);
                                std::ptr::copy_nonoverlapping(
                                    raw_buf.as_ptr(),
                                    f32_buf.as_mut_ptr().cast::<u8>(),
                                    copy_bytes,
                                );
                            }
                            #[cfg(not(target_endian = "little"))]
                            {
                                let (chunks, _) = raw_buf[..bytes_read].as_chunks::<4>();
                                for (dst, &chunk) in
                                    f32_buf[..sample_count].iter_mut().zip(chunks.iter())
                                {
                                    *dst = f32::from_le_bytes(chunk);
                                }
                            }
                        }
                        let _ = prod.push_slice(&f32_buf[..sample_count]);
                    }
                    Err(_) => break,
                }
            }
        }
    }

    let _ = audio_client.stop_stream();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_peak_f32_handles_empty_and_negative_samples() {
        assert_eq!(compute_peak_f32(&[]), 0.0);
        assert!((compute_peak_f32(&[0.1, -0.75, 0.4]) - 0.75).abs() < 1e-5);
        assert_eq!(compute_peak_f32(&[1.5, -2.0]), 1.0);
    }

    #[test]
    fn compute_peak_from_bytes_matches_f32_peak() {
        let mut bytes = Vec::new();
        for s in [0.2f32, -0.65, 0.3] {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        assert!((compute_peak_from_le_f32_bytes(&bytes) - 0.65).abs() < 1e-5);
    }

    #[test]
    fn linear_to_meter_level_maps_decibel_range_cleanly() {
        assert_eq!(linear_to_meter_level(0.0), 0.0);
        assert!((linear_to_meter_level(1.0) - 1.0).abs() < 1e-4);
        assert!((linear_to_meter_level(0.1) - (40.0 / 60.0)).abs() < 0.01);
        assert_eq!(linear_to_meter_level(0.0001), 0.0);
    }

    #[test]
    fn smooth_meter_has_instant_attack_and_smooth_decay() {
        assert_eq!(smooth_meter(0.1, 0.8, 0.016), 0.8);
        let decayed = smooth_meter(0.8, 0.0, 0.05);
        assert!(decayed < 0.8 && decayed > 0.4, "got {}", decayed);
    }
}
