//! Lock-free real-time multi-track 48 kHz stereo audio mixer.

use crate::dsp::{NoiseGate, soft_clip_f32};
use crate::{AudioDeviceKind, AudioError, compute_peak_f32, run_capture_to_ring};
use ringbuf::traits::{Consumer, Split};
use ringbuf::{HeapCons, HeapRb};
use rustcast_core::{MasterClock, MixedAudioPacket};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const MIXER_SAMPLE_RATE: u32 = 48_000;
pub const MIXER_CHANNELS: u16 = 2;
/// 20 ms at 48 kHz = 960 stereo frames = 1920 interleaved f32 samples (exact Opus/AAC packet size).
pub const MIXER_FRAME_COUNT: usize = 960;
pub const MIXER_PACKET_SAMPLES: usize = MIXER_FRAME_COUNT * (MIXER_CHANNELS as usize);
/// 200 ms lock-free ring buffer capacity per track.
const TRACK_RING_CAPACITY: usize = MIXER_PACKET_SAMPLES * 10;

/// Pure deterministic multi-track mixing core (unit-testable without OS audio hardware).
/// Sums each `(samples, gain, muted)` track into `out`, applies soft limiting, and returns master peak.
pub fn mix_frame_buffers(tracks: &[(&[f32], f32, bool)], out: &mut [f32]) -> f32 {
    out.fill(0.0);
    for &(samples, gain, muted) in tracks {
        if muted || gain <= 0.0001 {
            continue;
        }
        let len = samples.len().min(out.len());
        for i in 0..len {
            out[i] += samples[i] * gain;
        }
    }

    let mut master_peak = 0.0f32;
    for s in out.iter_mut() {
        *s = soft_clip_f32(*s);
        let a = s.abs();
        if a > master_peak {
            master_peak = a;
        }
    }
    master_peak
}

struct TrackControl {
    volume_bits: AtomicU32,
    muted: AtomicBool,
    noise_gate_enabled: AtomicBool,
    peak_bits: AtomicU32,
    stop_flag: AtomicBool,
}

impl TrackControl {
    fn new(volume: f32, noise_gate_enabled: bool) -> Self {
        Self {
            volume_bits: AtomicU32::new(volume.clamp(0.0, 1.5).to_bits()),
            muted: AtomicBool::new(false),
            noise_gate_enabled: AtomicBool::new(noise_gate_enabled),
            peak_bits: AtomicU32::new(0.0f32.to_bits()),
            stop_flag: AtomicBool::new(false),
        }
    }
}

struct ActiveTrackState {
    control: Arc<TrackControl>,
    consumer: HeapCons<f32>,
    gate: NoiseGate,
    scratch: Vec<f32>,
    capture_thread: Option<JoinHandle<()>>,
}

impl Drop for ActiveTrackState {
    fn drop(&mut self) {
        self.control.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.capture_thread.take() {
            let _ = handle.join();
        }
    }
}

type AudioSinkList = Arc<Mutex<Vec<(u64, SyncSender<MixedAudioPacket>)>>>;

struct OneShotClip {
    samples: Arc<[f32]>,
    pos: usize,
    gain: f32,
}

type OneShotList = Arc<Mutex<Vec<OneShotClip>>>;

/// Real-time 48 kHz stereo mixer combining all desktop loopback & microphone tracks
/// via lock-free SPSC ring buffers onto a single synchronized [`MasterClock`].
pub struct AudioMixer {
    tracks: Arc<Mutex<HashMap<u64, ActiveTrackState>>>,
    controls: Arc<Mutex<HashMap<u64, Arc<TrackControl>>>>,
    master_peak_bits: Arc<AtomicU32>,
    packet_sinks: AudioSinkList,
    active_sink_count: Arc<AtomicUsize>,
    oneshots: OneShotList,
    active_oneshot_count: Arc<AtomicUsize>,
    next_sink_id: AtomicU64,
    stop_flag: Arc<AtomicBool>,
    mixer_thread: Option<JoinHandle<()>>,
}

impl AudioMixer {
    pub fn start(clock: MasterClock) -> Result<Self, AudioError> {
        let tracks: Arc<Mutex<HashMap<u64, ActiveTrackState>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let controls: Arc<Mutex<HashMap<u64, Arc<TrackControl>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let master_peak_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let packet_sinks: AudioSinkList = Arc::new(Mutex::new(Vec::new()));
        let active_sink_count = Arc::new(AtomicUsize::new(0));
        let oneshots: OneShotList = Arc::new(Mutex::new(Vec::new()));
        let active_oneshot_count = Arc::new(AtomicUsize::new(0));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let tracks_bg = Arc::clone(&tracks);
        let peak_bg = Arc::clone(&master_peak_bits);
        let sinks_bg = Arc::clone(&packet_sinks);
        let sink_cnt_bg = Arc::clone(&active_sink_count);
        let oneshots_bg = Arc::clone(&oneshots);
        let oneshot_cnt_bg = Arc::clone(&active_oneshot_count);
        let stop_bg = Arc::clone(&stop_flag);

        let mixer_thread = thread::Builder::new()
            .name("rustcast-audio-mixer".to_owned())
            .spawn(move || {
                run_mixer_loop(
                    clock,
                    tracks_bg,
                    peak_bg,
                    sinks_bg,
                    sink_cnt_bg,
                    oneshots_bg,
                    oneshot_cnt_bg,
                    stop_bg,
                );
            })
            .map_err(|e| AudioError::InitFailed(e.to_string()))?;

        Ok(Self {
            tracks,
            controls,
            master_peak_bits,
            packet_sinks,
            active_sink_count,
            oneshots,
            active_oneshot_count,
            next_sink_id: AtomicU64::new(1),
            stop_flag,
            mixer_thread: Some(mixer_thread),
        })
    }

    /// Registers and starts capturing a new audio track (Desktop loopback or Microphone).
    pub fn add_track(
        &self,
        track_id: u64,
        kind: AudioDeviceKind,
        device_id: Option<String>,
        volume: f32,
        noise_gate_enabled: bool,
    ) {
        self.remove_track(track_id);

        let control = Arc::new(TrackControl::new(volume, noise_gate_enabled));
        let rb = HeapRb::<f32>::new(TRACK_RING_CAPACITY);
        let (prod, cons) = rb.split();

        let ctrl_bg = Arc::clone(&control);
        let thread_name = format!("rustcast-track-{}", track_id);
        let capture_thread = thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                if let Err(err) =
                    run_capture_to_ring(kind, device_id.as_deref(), prod, &ctrl_bg.stop_flag)
                {
                    tracing::warn!(%err, track_id, ?kind, "Audio track capture ended");
                }
            })
            .ok();

        let state = ActiveTrackState {
            control: Arc::clone(&control),
            consumer: cons,
            gate: NoiseGate::new(MIXER_SAMPLE_RATE, -38.0),
            scratch: vec![0.0; MIXER_PACKET_SAMPLES],
            capture_thread,
        };

        self.controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(track_id, control);
        self.tracks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(track_id, state);
    }

    pub fn remove_track(&self, track_id: u64) {
        self.controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&track_id);
        // Dropping ActiveTrackState outside the map lock stops & joins its WASAPI thread cleanly.
        let removed = self
            .tracks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&track_id);
        drop(removed);
    }

    pub fn set_track_volume(&self, track_id: u64, volume: f32) {
        if let Some(ctrl) = self
            .controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&track_id)
        {
            ctrl.volume_bits
                .store(volume.clamp(0.0, 1.5).to_bits(), Ordering::Relaxed);
        }
    }

    pub fn set_track_muted(&self, track_id: u64, muted: bool) {
        if let Some(ctrl) = self
            .controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&track_id)
        {
            ctrl.muted.store(muted, Ordering::Relaxed);
        }
    }

    pub fn set_track_noise_gate(&self, track_id: u64, enabled: bool) {
        if let Some(ctrl) = self
            .controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&track_id)
        {
            ctrl.noise_gate_enabled.store(enabled, Ordering::Relaxed);
        }
    }

    pub fn track_peak_linear(&self, track_id: u64) -> f32 {
        self.controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&track_id)
            .map(|c| f32::from_bits(c.peak_bits.load(Ordering::Relaxed)))
            .unwrap_or(0.0)
    }

    pub fn master_peak_linear(&self) -> f32 {
        f32::from_bits(self.master_peak_bits.load(Ordering::Relaxed))
    }

    /// Attaches an independent downstream receiver (Recording, Save Last 30s, RTMP Stream)
    /// so multiple outputs can receive mixed 48 kHz audio simultaneously without conflict.
    pub fn attach_sink(&self) -> (u64, mpsc::Receiver<MixedAudioPacket>) {
        let id = self.next_sink_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::sync_channel(32);
        let mut sinks = self
            .packet_sinks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        sinks.push((id, tx));
        self.active_sink_count.store(sinks.len(), Ordering::Release);
        (id, rx)
    }

    pub fn detach_sink(&self, sink_id: u64) {
        let mut sinks = self
            .packet_sinks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        sinks.retain(|(id, _)| *id != sink_id);
        self.active_sink_count.store(sinks.len(), Ordering::Release);
    }

    /// Injects a one-shot 48 kHz stereo `f32` sound effect (e.g. Follow/Sub/Donation alert sound)
    /// directly into the master stream mix with zero idle lock overhead.
    pub fn play_oneshot(&self, samples: Arc<[f32]>, gain: f32) {
        let gain = gain.clamp(0.0, 1.5);
        if samples.is_empty() || gain <= 0.001 {
            return;
        }
        let mut clips = self.oneshots.lock().unwrap_or_else(|e| e.into_inner());
        if clips.len() >= 4 {
            clips.remove(0);
        }
        clips.push(OneShotClip {
            samples,
            pos: 0,
            gain,
        });
        self.active_oneshot_count.store(clips.len(), Ordering::Release);
    }
}

impl Drop for AudioMixer {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.mixer_thread.take() {
            let _ = handle.join();
        }
        self.tracks.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

#[allow(clippy::too_many_arguments)]
fn run_mixer_loop(
    clock: MasterClock,
    tracks: Arc<Mutex<HashMap<u64, ActiveTrackState>>>,
    master_peak_bits: Arc<AtomicU32>,
    packet_sinks: AudioSinkList,
    active_sink_count: Arc<AtomicUsize>,
    oneshots: OneShotList,
    active_oneshot_count: Arc<AtomicUsize>,
    stop_flag: Arc<AtomicBool>,
) {
    let tick = Duration::from_millis(20);
    let mut next_deadline = Instant::now() + tick;
    let mut master_buf = vec![0.0f32; MIXER_PACKET_SAMPLES];

    while !stop_flag.load(Ordering::Acquire) {
        let now = Instant::now();
        if next_deadline > now {
            thread::sleep(next_deadline - now);
        }
        next_deadline += tick;
        // Avoid catch-up bursts if Windows slept or resumed
        let after = Instant::now();
        if next_deadline + Duration::from_millis(80) < after {
            next_deadline = after + tick;
        }

        master_buf.fill(0.0);

        {
            let mut map = tracks.lock().unwrap_or_else(|e| e.into_inner());
            for state in map.values_mut() {
                let popped = state.consumer.pop_slice(&mut state.scratch);
                if popped == 0 {
                    state
                        .control
                        .peak_bits
                        .store(0.0f32.to_bits(), Ordering::Relaxed);
                    continue;
                }

                if state.control.noise_gate_enabled.load(Ordering::Relaxed) {
                    state.gate.process_stereo_interleaved(&mut state.scratch[..popped]);
                }

                let muted = state.control.muted.load(Ordering::Relaxed);
                let vol = f32::from_bits(state.control.volume_bits.load(Ordering::Relaxed));

                if muted || vol <= 0.0001 {
                    state
                        .control
                        .peak_bits
                        .store(0.0f32.to_bits(), Ordering::Relaxed);
                    continue;
                }

                let post_peak = (compute_peak_f32(&state.scratch[..popped]) * vol).min(1.0);
                state
                    .control
                    .peak_bits
                    .store(post_peak.to_bits(), Ordering::Relaxed);

                for (dst, &src) in master_buf.iter_mut().zip(state.scratch[..popped].iter()) {
                    *dst += src * vol;
                }
            }
        }

        // Mix any active one-shot alert sounds directly into stream master (0 locks when idle!)
        if active_oneshot_count.load(Ordering::Acquire) > 0 {
            let mut clips = oneshots.lock().unwrap_or_else(|e| e.into_inner());
            for clip in clips.iter_mut() {
                let rem = clip.samples.len().saturating_sub(clip.pos);
                let take = rem.min(master_buf.len());
                for (dst, &src) in master_buf[..take]
                    .iter_mut()
                    .zip(&clip.samples[clip.pos..clip.pos + take])
                {
                    *dst += src * clip.gain;
                }
                clip.pos += take;
            }
            clips.retain(|c| c.pos < c.samples.len());
            active_oneshot_count.store(clips.len(), Ordering::Release);
        }

        let mut master_peak = 0.0f32;
        for s in &mut master_buf {
            *s = soft_clip_f32(*s);
            let a = s.abs();
            if a > master_peak {
                master_peak = a;
            }
        }
        master_peak_bits.store(master_peak.to_bits(), Ordering::Relaxed);

        if active_sink_count.load(Ordering::Acquire) > 0 {
            let mut sinks = packet_sinks.lock().unwrap_or_else(|e| e.into_inner());
            if !sinks.is_empty() {
                let pts_us = clock.now_pts_us();
                let shared_samples: Arc<[f32]> = Arc::from(master_buf.as_slice());
                sinks.retain(|(_, tx)| {
                    let pkt = MixedAudioPacket {
                        pts_us,
                        sample_rate: MIXER_SAMPLE_RATE,
                        channels: MIXER_CHANNELS,
                        samples: Arc::clone(&shared_samples),
                    };
                    !matches!(tx.try_send(pkt), Err(mpsc::TrySendError::Disconnected(_)))
                });
                active_sink_count.store(sinks.len(), Ordering::Release);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mix_frame_buffers_sums_tracks_with_gain_and_respects_mute() {
        let a = [0.2f32, -0.2, 0.4, -0.4];
        let b = [0.3f32, 0.3, 0.3, 0.3];
        let c = [0.9f32, 0.9, 0.9, 0.9];
        let mut out = [0.0f32; 4];

        let peak = mix_frame_buffers(
            &[(&a, 1.0, false), (&b, 0.5, false), (&c, 1.0, true)],
            &mut out,
        );

        assert!((out[0] - 0.35).abs() < 1e-5, "got {:?}", out);
        assert!((out[1] - (-0.05)).abs() < 1e-5, "got {:?}", out);
        assert!((out[2] - 0.55).abs() < 1e-5, "got {:?}", out);
        assert!((peak - 0.55).abs() < 1e-5, "got peak {}", peak);
    }

    #[test]
    fn mix_frame_buffers_soft_limits_when_tracks_exceed_full_scale() {
        let loud = [0.9f32, -0.9, 0.9, -0.9];
        let mut out = [0.0f32; 4];
        let peak = mix_frame_buffers(&[(&loud, 1.0, false), (&loud, 1.0, false)], &mut out);
        assert!(peak <= 1.0 && peak > 0.85, "got peak {}", peak);
        assert!(out.iter().all(|&s| (-1.0..=1.0).contains(&s)));
    }
}
