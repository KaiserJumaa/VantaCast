//! Zero-overhead native alert sound effects engine (0% GPU, 0% Chromium/CEF).
//!
//! - Built-in synthesized studio chimes (Follow, Sub, Gift/Donation, Default) so every user
//!   gets crisp alert audio immediately out of the box.
//! - Native Windows Media Foundation (`MFCreateSourceReaderFromURL`) decoder supporting
//!   `.wav`, `.mp3`, `.m4a`, `.aac`, `.flac`, and `.wma` -> 48 kHz stereo `f32` PCM.
//! - Short-lived one-shot WASAPI shared-mode render playback for local headphone monitoring.

use crate::AudioError;
use crate::mixer::{MIXER_CHANNELS, MIXER_SAMPLE_RATE};
use std::f32::consts::PI;
use std::path::Path;
use std::sync::Arc;
use std::thread;
use wasapi::{DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat};
use windows::Win32::Media::MediaFoundation::{
    MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SOURCE_READER_FIRST_AUDIO_STREAM, MF_VERSION,
    MFAudioFormat_Float, MFCreateMediaType, MFCreateSourceReaderFromURL, MFMediaType_Audio,
    MFShutdown, MFStartup, MFSTARTUP_NOSOCKET,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::core::PCWSTR;

/// Maximum alert clip length (15 seconds at 48 kHz stereo) so accidental large files never bloat RAM.
const MAX_ALERT_SAMPLES: usize = (MIXER_SAMPLE_RATE as usize) * (MIXER_CHANNELS as usize) * 15;

/// Built-in chime variations matching the viewer interaction type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AlertSoundTone {
    Default,
    Follow,
    Sub,
    GiftOrDonation,
}

/// Generates a clean, modern 48 kHz stereo `f32` studio chime (zero disk I/O, ~0.48 s).
pub fn synthesize_default_chime(tone: AlertSoundTone) -> Arc<[f32]> {
    let sr = MIXER_SAMPLE_RATE as f32;
    let notes: &[(f32, f32, f32)] = match tone {
        // (start_sec, duration_sec, freq_hz)
        AlertSoundTone::Default | AlertSoundTone::Follow => &[
            (0.00, 0.24, 587.33), // D5
            (0.11, 0.36, 880.00), // A5
        ],
        AlertSoundTone::Sub => &[
            (0.00, 0.22, 523.25), // C5
            (0.09, 0.24, 659.25), // E5
            (0.18, 0.38, 783.99), // G5
        ],
        AlertSoundTone::GiftOrDonation => &[
            (0.00, 0.18, 587.33),  // D5
            (0.08, 0.20, 739.99),  // F#5
            (0.16, 0.22, 880.00),  // A5
            (0.24, 0.42, 1174.66), // D6
        ],
    };

    let total_secs = notes
        .iter()
        .map(|&(s, d, _)| s + d)
        .fold(0.48f32, f32::max);
    let total_frames = (total_secs * sr).ceil() as usize;
    let mut pcm = vec![0.0f32; total_frames * 2];

    for &(start_s, dur_s, freq) in notes {
        let start_idx = (start_s * sr) as usize;
        let len_frames = (dur_s * sr) as usize;
        let attack = (0.008 * sr).max(1.0);
        for i in 0..len_frames {
            let frame = start_idx + i;
            if frame >= total_frames {
                break;
            }
            let t = i as f32 / sr;
            let env_attack = (i as f32 / attack).min(1.0);
            let env_decay = (-t * (5.2 / dur_s.max(0.1))).exp();
            let env = env_attack * env_decay;
            // Warm fundamental + gentle 2nd harmonic
            let s = ((2.0 * PI * freq * t).sin() * 0.80
                + (2.0 * PI * freq * 2.0 * t).sin() * 0.18)
                * env
                * 0.34;
            pcm[frame * 2] += s;
            pcm[frame * 2 + 1] += s;
        }
    }

    for s in &mut pcm {
        *s = s.clamp(-0.92, 0.92);
    }
    Arc::from(pcm)
}

struct MfGuard;
impl Drop for MfGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

/// Decodes any Windows-supported audio file (`.wav`, `.mp3`, `.m4a`, `.aac`, `.flac`, `.wma`)
/// directly to 48 kHz stereo `f32` interleaved PCM via native Media Foundation `IMFSourceReader`.
pub fn decode_audio_file_to_48k_stereo(path: &Path) -> Result<Arc<[f32]>, AudioError> {
    if !path.is_file() {
        return Err(AudioError::InitFailed(format!(
            "audio file not found: {}",
            path.display()
        )));
    }

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)
            .map_err(|e| AudioError::InitFailed(format!("MFStartup: {e}")))?;
        let _guard = MfGuard;

        let mut wide: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().collect();
        wide.push(0);

        let reader = MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), None).map_err(|e| {
            AudioError::InitFailed(format!("cannot open audio '{}': {e}", path.display()))
        })?;

        let stream_idx = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
        let out_type = MFCreateMediaType()
            .map_err(|e| AudioError::InitFailed(format!("MFCreateMediaType: {e}")))?;
        out_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .map_err(|e| AudioError::InitFailed(format!("SetGUID(Audio): {e}")))?;
        out_type
            .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)
            .map_err(|e| AudioError::InitFailed(format!("SetGUID(Float): {e}")))?;
        out_type
            .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, MIXER_CHANNELS as u32)
            .map_err(|e| AudioError::InitFailed(format!("SetUINT32(Channels): {e}")))?;
        out_type
            .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, MIXER_SAMPLE_RATE)
            .map_err(|e| AudioError::InitFailed(format!("SetUINT32(SampleRate): {e}")))?;
        out_type
            .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 32)
            .map_err(|e| AudioError::InitFailed(format!("SetUINT32(Bits): {e}")))?;

        reader
            .SetCurrentMediaType(stream_idx, None, &out_type)
            .map_err(|e| AudioError::InitFailed(format!("SetCurrentMediaType(48k f32): {e}")))?;

        let mut pcm: Vec<f32> = Vec::with_capacity(MIXER_SAMPLE_RATE as usize * 2);
        loop {
            let mut flags: u32 = 0;
            let mut sample_opt = None;
            reader
                .ReadSample(stream_idx, 0, None, Some(&mut flags), None, Some(&mut sample_opt))
                .map_err(|e| AudioError::InitFailed(format!("ReadSample: {e}")))?;

            if let Some(sample) = sample_opt {
                let buf = sample
                    .ConvertToContiguousBuffer()
                    .map_err(|e| AudioError::InitFailed(format!("ConvertToContiguousBuffer: {e}")))?;
                let mut ptr: *mut u8 = std::ptr::null_mut();
                let mut cur_len: u32 = 0;
                buf.Lock(&mut ptr, None, Some(&mut cur_len))
                    .map_err(|e| AudioError::InitFailed(format!("Buffer::Lock: {e}")))?;
                let raw = std::slice::from_raw_parts(ptr, cur_len as usize);
                let (chunks, _) = raw.as_chunks::<4>();
                let remaining = MAX_ALERT_SAMPLES.saturating_sub(pcm.len());
                for &c in chunks.iter().take(remaining) {
                    let v = f32::from_le_bytes(c);
                    pcm.push(if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 });
                }
                let _ = buf.Unlock();
            }

            // MF_SOURCE_READERF_ENDOFSTREAM = 0x2
            if (flags & 0x2) != 0 || pcm.len() >= MAX_ALERT_SAMPLES {
                break;
            }
        }

        if pcm.is_empty() {
            return Err(AudioError::InitFailed(
                "audio file contained no playable PCM samples".to_owned(),
            ));
        }

        Ok(Arc::from(pcm))
    }
}

/// Plays a 48 kHz stereo `f32` PCM clip once on the default Windows playback device
/// (headphones/speakers) on a short-lived background thread (0% idle threads, 0% GPU).
pub fn play_pcm_on_default_output(samples: Arc<[f32]>, gain: f32) {
    let gain = gain.clamp(0.0, 1.5);
    if samples.is_empty() || gain <= 0.001 {
        return;
    }
    let _ = thread::Builder::new()
        .name("rustcast-alert-sfx".to_owned())
        .spawn(move || {
            if let Err(err) = play_pcm_blocking(&samples, gain) {
                tracing::debug!(%err, "Local alert sound playback skipped");
            }
        });
}

fn play_pcm_blocking(samples: &[f32], gain: f32) -> Result<(), AudioError> {
    let _ = wasapi::initialize_mta();
    let enumerator = DeviceEnumerator::new()
        .map_err(|e| AudioError::InitFailed(format!("DeviceEnumerator: {e}")))?;
    let device = enumerator
        .get_default_device(Direction::Render)
        .map_err(|e| AudioError::DeviceNotFound(e.to_string()))?;
    let mut audio_client = device
        .get_iaudioclient()
        .map_err(|e| AudioError::InitFailed(format!("get_iaudioclient: {e}")))?;

    let desired_format = WaveFormat::new(
        32,
        32,
        SampleType::Float,
        MIXER_SAMPLE_RATE as usize,
        MIXER_CHANNELS as usize,
        None,
    );
    let (_def_time, min_time) = audio_client
        .get_device_period()
        .map_err(|e| AudioError::InitFailed(format!("get_device_period: {e}")))?;

    let mode = StreamMode::EventsShared {
        autoconvert: true,
        buffer_duration_hns: (min_time * 4).max(200_000),
    };
    audio_client
        .initialize_client(&desired_format, Direction::Render, mode, None)
        .map_err(|e| AudioError::InitFailed(format!("initialize_client: {e}")))?;

    let h_event = audio_client
        .set_get_eventhandle()
        .map_err(|e| AudioError::InitFailed(format!("set_get_eventhandle: {e}")))?;
    let render_client = audio_client
        .get_audiorenderclient()
        .map_err(|e| AudioError::InitFailed(format!("get_audiorenderclient: {e}")))?;
    let buffer_frames = audio_client
        .get_buffer_size()
        .map_err(|e| AudioError::InitFailed(format!("get_buffer_size: {e}")))?
        as usize;

    let total_frames = samples.len() / 2;
    let mut frame_cursor = 0usize;
    let mut byte_buf: Vec<u8> = Vec::with_capacity(buffer_frames * 8);

    // Pre-fill initial buffer before starting playback
    let first_take = buffer_frames.min(total_frames);
    if first_take > 0 {
        byte_buf.clear();
        for &s in &samples[..first_take * 2] {
            byte_buf.extend_from_slice(&(s * gain).clamp(-1.0, 1.0).to_le_bytes());
        }
        render_client
            .write_to_device(&byte_buf, None)
            .map_err(|e| AudioError::InitFailed(format!("write_to_device: {e}")))?;
        frame_cursor += first_take;
    }

    audio_client
        .start_stream()
        .map_err(|e| AudioError::InitFailed(format!("start_stream: {e}")))?;

    let mut drain_ticks = 0u32;
    while frame_cursor < total_frames || drain_ticks < 3 {
        if h_event.wait_for_event(250).is_err() {
            break;
        }
        let padding = audio_client.get_current_padding().unwrap_or(0) as usize;
        let avail = buffer_frames.saturating_sub(padding);
        if avail == 0 {
            continue;
        }

        if frame_cursor < total_frames {
            let take = avail.min(total_frames - frame_cursor);
            byte_buf.clear();
            let start = frame_cursor * 2;
            let end = (frame_cursor + take) * 2;
            for &s in &samples[start..end] {
                byte_buf.extend_from_slice(&(s * gain).clamp(-1.0, 1.0).to_le_bytes());
            }
            if render_client.write_to_device(&byte_buf, None).is_err() {
                break;
            }
            frame_cursor += take;
        } else {
            // Write silence to flush remaining buffered audio cleanly before stopping
            byte_buf.clear();
            byte_buf.resize(avail * 8, 0);
            let _ = render_client.write_to_device(&byte_buf, None);
            drain_ticks += 1;
        }
    }

    let _ = audio_client.stop_stream();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_chimes_synthesize_valid_bounded_stereo_pcm() {
        for tone in [
            AlertSoundTone::Default,
            AlertSoundTone::Follow,
            AlertSoundTone::Sub,
            AlertSoundTone::GiftOrDonation,
        ] {
            let pcm = synthesize_default_chime(tone);
            assert!(pcm.len() > 20_000, "chime too short for {tone:?}");
            assert_eq!(pcm.len() % 2, 0, "must be stereo interleaved");
            assert!(pcm.iter().all(|&s| s.is_finite() && (-1.0..=1.0).contains(&s)));
            let peak = pcm.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
            assert!(peak > 0.15 && peak <= 0.95, "unexpected peak {peak} for {tone:?}");
        }
    }

    #[test]
    fn decode_wav_via_media_foundation_produces_48k_stereo_pcm() {
        // Write a tiny valid 48 kHz 16-bit mono WAV to temp dir and decode it via MF
        let tmp = std::env::temp_dir().join("vantacast_test_alert_beep.wav");
        let sr = 48_000u32;
        let frames = 4800u32; // 0.1 s
        let data_bytes = frames * 2;
        let mut wav = Vec::with_capacity(44 + data_bytes as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&sr.to_le_bytes());
        wav.extend_from_slice(&(sr * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..frames {
            let s = ((2.0 * PI * 440.0 * (i as f32 / sr as f32)).sin() * 16000.0) as i16;
            wav.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(&tmp, &wav).expect("write temp wav");

        let decoded = decode_audio_file_to_48k_stereo(&tmp).expect("MF decode wav");
        let _ = std::fs::remove_file(&tmp);

        assert!(decoded.len() >= 9000, "expected ~9600 stereo samples, got {}", decoded.len());
        assert_eq!(decoded.len() % 2, 0);
        let peak = decoded.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        assert!(peak > 0.25 && peak <= 1.0, "unexpected decoded peak {peak}");
    }
}
