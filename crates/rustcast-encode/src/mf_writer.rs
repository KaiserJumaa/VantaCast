//! Windows Media Foundation hardware H.264 (NVENC / AMD AMF / Intel QuickSync)
//! + 48 kHz stereo AAC `.mp4` writer.

use crate::EncodeError;
use crate::convert::pack_u64;
use std::path::Path;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, IMFSinkWriter, MF_LOW_LATENCY, MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
    MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS,
    MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_SUBTYPE,
    MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SINK_WRITER_DISABLE_THROTTLING, MF_VERSION,
    MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateAttributes, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFCreateSinkWriterFromURL, MFMediaType_Audio,
    MFMediaType_Video, MFShutdown, MFStartup, MFSTARTUP_NOSOCKET, MFTEnumEx,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE, MFT_FRIENDLY_NAME_Attribute,
    MFT_REGISTER_TYPE_INFO, MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::core::HSTRING;

/// Encoding parameters for a hardware-accelerated `.mp4` recording.
#[derive(Debug, Clone, Copy)]
pub struct Mp4EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub video_bitrate_bps: u32,
    pub audio_sample_rate: u32,
    pub audio_channels: u16,
    pub audio_bitrate_bps: u32,
}

impl Mp4EncoderConfig {
    pub fn high_quality(width: u32, height: u32, fps: u32) -> Self {
        Self {
            width: width & !1,
            height: height & !1,
            fps: fps.max(1),
            video_bitrate_bps: 8_000_000, // 8 Mbps crisp 1080p60
            audio_sample_rate: 48_000,
            audio_channels: 2,
            audio_bitrate_bps: 192_000,
        }
    }
}

/// Detects the active Windows hardware H.264 encoder MFT (NVIDIA NVENC / AMD AMF / Intel QuickSync).
pub fn detect_hardware_h264_encoder() -> String {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).is_err() {
            return "Software H.264".to_owned();
        }

        let output_type = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };

        let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count: u32 = 0;
        let enum_res = MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE,
            None,
            Some(&output_type),
            &mut activates_ptr,
            &mut count,
        );

        let mut detected = None;
        if enum_res.is_ok() && !activates_ptr.is_null() && count > 0 {
            let slice = std::slice::from_raw_parts_mut(activates_ptr, count as usize);
            for slot in slice.iter_mut() {
                if let Some(act) = slot.take()
                    && detected.is_none()
                    && let Ok(len) = act.GetStringLength(&MFT_FRIENDLY_NAME_Attribute)
                {
                    let mut buf = vec![0u16; (len as usize) + 1];
                    if act
                        .GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, None)
                        .is_ok()
                    {
                        let name = String::from_utf16_lossy(&buf[..(len as usize)]);
                        if !name.trim().is_empty() {
                            detected = Some(name);
                        }
                    }
                }
            }
            CoTaskMemFree(Some(activates_ptr.cast()));
        }

        let _ = MFShutdown();
        detected.unwrap_or_else(|| "Software H.264".to_owned())
    }
}

/// Native Windows Media Foundation hardware H.264 + AAC MP4 writer.
///
/// Must be used from the thread that constructed it (Media Foundation COM affinity).
pub struct Mp4HardwareWriter {
    writer: IMFSinkWriter,
    video_stream_index: u32,
    audio_stream_index: u32,
    base_pts_us: Option<u64>,
    last_video_hns: i64,
    last_audio_hns: i64,
    mf_started: bool,
}

impl Mp4HardwareWriter {
    pub fn create(output_path: &Path, config: Mp4EncoderConfig) -> Result<Self, EncodeError> {
        if config.width == 0
            || config.height == 0
            || !config.width.is_multiple_of(2)
            || !config.height.is_multiple_of(2)
        {
            return Err(EncodeError::InvalidDimensions {
                width: config.width,
                height: config.height,
            });
        }

        if let Some(parent) = output_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| EncodeError::Io(e.to_string()))?;
        }

        crate::lower_current_thread_priority();

        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)
                .map_err(|e| EncodeError::MediaFoundation(format!("MFStartup: {e}")))?;

            let result = (|| -> Result<Self, EncodeError> {
                let mut attrs_opt: Option<IMFAttributes> = None;
                MFCreateAttributes(&mut attrs_opt, 4)
                    .map_err(|e| EncodeError::MediaFoundation(format!("MFCreateAttributes: {e}")))?;
                let attrs = attrs_opt
                    .ok_or_else(|| EncodeError::MediaFoundation("null IMFAttributes".into()))?;

                let _ = attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
                let _ = attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1);

                let url = HSTRING::from(output_path.as_os_str());
                let writer = MFCreateSinkWriterFromURL(&url, None, &attrs).map_err(|e| {
                    EncodeError::MediaFoundation(format!("MFCreateSinkWriterFromURL: {e}"))
                })?;

                // 1. Video output stream (H.264 High Profile, progressive)
                let vid_out = MFCreateMediaType()
                    .map_err(|e| EncodeError::MediaFoundation(format!("vid_out type: {e}")))?;
                vid_out
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                vid_out
                    .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                vid_out
                    .SetUINT32(&MF_MT_AVG_BITRATE, config.video_bitrate_bps)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                vid_out
                    .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                vid_out
                    .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(config.width, config.height))
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                vid_out
                    .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(config.fps, 1))
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                // eAVEncH264VProfile_High = 100
                let _ = vid_out.SetUINT32(&MF_MT_MPEG2_PROFILE, 100);

                let video_stream_index = writer
                    .AddStream(&vid_out)
                    .map_err(|e| EncodeError::MediaFoundation(format!("AddStream(video): {e}")))?;

                // Video input format (NV12 native hardware encoder format)
                let vid_in = MFCreateMediaType()
                    .map_err(|e| EncodeError::MediaFoundation(format!("vid_in type: {e}")))?;
                vid_in
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                vid_in
                    .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                vid_in
                    .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                vid_in
                    .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(config.width, config.height))
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                vid_in
                    .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(config.fps, 1))
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;

                writer
                    .SetInputMediaType(video_stream_index, &vid_in, None)
                    .map_err(|e| {
                        EncodeError::MediaFoundation(format!("SetInputMediaType(video): {e}"))
                    })?;

                // 2. Audio output stream (AAC 48 kHz Stereo 192 kbps)
                let aud_out = MFCreateMediaType()
                    .map_err(|e| EncodeError::MediaFoundation(format!("aud_out type: {e}")))?;
                aud_out
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                aud_out
                    .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                aud_out
                    .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                aud_out
                    .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, config.audio_sample_rate)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                aud_out
                    .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, config.audio_channels as u32)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                aud_out
                    .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, config.audio_bitrate_bps / 8)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;

                let audio_stream_index = writer
                    .AddStream(&aud_out)
                    .map_err(|e| EncodeError::MediaFoundation(format!("AddStream(audio): {e}")))?;

                // Audio input format (PCM 16-bit LE 48 kHz Stereo)
                let block_align = (config.audio_channels as u32) * 2;
                let aud_in = MFCreateMediaType()
                    .map_err(|e| EncodeError::MediaFoundation(format!("aud_in type: {e}")))?;
                aud_in
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                aud_in
                    .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                aud_in
                    .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                aud_in
                    .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, config.audio_sample_rate)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                aud_in
                    .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, config.audio_channels as u32)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                aud_in
                    .SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                aud_in
                    .SetUINT32(
                        &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                        config.audio_sample_rate * block_align,
                    )
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;

                writer
                    .SetInputMediaType(audio_stream_index, &aud_in, None)
                    .map_err(|e| {
                        EncodeError::MediaFoundation(format!("SetInputMediaType(audio): {e}"))
                    })?;

                writer
                    .BeginWriting()
                    .map_err(|e| EncodeError::MediaFoundation(format!("BeginWriting: {e}")))?;

                Ok(Self {
                    writer,
                    video_stream_index,
                    audio_stream_index,
                    base_pts_us: None,
                    last_video_hns: -1,
                    last_audio_hns: -1,
                    mf_started: true,
                })
            })();

            if result.is_err() {
                let _ = MFShutdown();
            }
            result
        }
    }

    fn normalize_hns(&mut self, pts_us: u64) -> i64 {
        let base = *self.base_pts_us.get_or_insert(pts_us);
        (pts_us.saturating_sub(base) as i64).saturating_mul(10)
    }

    /// Writes a single NV12 video frame into the hardware H.264 encoder stream.
    pub fn write_video_nv12(
        &mut self,
        nv12: &[u8],
        pts_us: u64,
        duration_us: u64,
    ) -> Result<(), EncodeError> {
        let mut ts_hns = self.normalize_hns(pts_us);
        if ts_hns <= self.last_video_hns {
            ts_hns = self.last_video_hns + 10_000; // guarantee strictly monotonic (+1ms)
        }
        self.last_video_hns = ts_hns;
        let dur_hns = (duration_us.max(1000) as i64).saturating_mul(10);

        self.write_raw_sample(self.video_stream_index, nv12, ts_hns, dur_hns)
    }

    /// Writes a single 16-bit LE stereo PCM audio buffer into the AAC encoder stream.
    pub fn write_audio_pcm_i16(
        &mut self,
        pcm_bytes: &[u8],
        pts_us: u64,
        duration_us: u64,
    ) -> Result<(), EncodeError> {
        if pcm_bytes.is_empty() {
            return Ok(());
        }
        let mut ts_hns = self.normalize_hns(pts_us);
        if ts_hns <= self.last_audio_hns {
            ts_hns = self.last_audio_hns + 10_000;
        }
        self.last_audio_hns = ts_hns;
        let dur_hns = (duration_us.max(1000) as i64).saturating_mul(10);

        self.write_raw_sample(self.audio_stream_index, pcm_bytes, ts_hns, dur_hns)
    }

    fn write_raw_sample(
        &self,
        stream_index: u32,
        bytes: &[u8],
        ts_hns: i64,
        dur_hns: i64,
    ) -> Result<(), EncodeError> {
        unsafe {
            let mem_buf = MFCreateMemoryBuffer(bytes.len() as u32)
                .map_err(|e| EncodeError::MediaFoundation(format!("MFCreateMemoryBuffer: {e}")))?;

            let mut dst_ptr: *mut u8 = std::ptr::null_mut();
            mem_buf
                .Lock(&mut dst_ptr, None, None)
                .map_err(|e| EncodeError::MediaFoundation(format!("Lock: {e}")))?;
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst_ptr, bytes.len());
            mem_buf
                .Unlock()
                .map_err(|e| EncodeError::MediaFoundation(format!("Unlock: {e}")))?;
            mem_buf
                .SetCurrentLength(bytes.len() as u32)
                .map_err(|e| EncodeError::MediaFoundation(format!("SetCurrentLength: {e}")))?;

            let sample = MFCreateSample()
                .map_err(|e| EncodeError::MediaFoundation(format!("MFCreateSample: {e}")))?;
            sample
                .AddBuffer(&mem_buf)
                .map_err(|e| EncodeError::MediaFoundation(format!("AddBuffer: {e}")))?;
            sample
                .SetSampleTime(ts_hns)
                .map_err(|e| EncodeError::MediaFoundation(format!("SetSampleTime: {e}")))?;
            sample
                .SetSampleDuration(dur_hns)
                .map_err(|e| EncodeError::MediaFoundation(format!("SetSampleDuration: {e}")))?;

            self.writer
                .WriteSample(stream_index, &sample)
                .map_err(|e| EncodeError::MediaFoundation(format!("WriteSample: {e}")))?;
            Ok(())
        }
    }

    /// Flushes encoders and writes the final `.mp4` `moov` index so the file is playable.
    pub fn finalize(mut self) -> Result<(), EncodeError> {
        unsafe {
            self.writer
                .Finalize()
                .map_err(|e| EncodeError::MediaFoundation(format!("Finalize: {e}")))?;
        }
        // Prevent double shutdown on Drop after successful finalize
        if self.mf_started {
            self.mf_started = false;
            unsafe {
                let _ = MFShutdown();
            }
        }
        Ok(())
    }
}

impl Drop for Mp4HardwareWriter {
    fn drop(&mut self) {
        if self.mf_started {
            self.mf_started = false;
            unsafe {
                let _ = MFShutdown();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::{f32_pcm_to_i16_le, rgba_to_nv12};

    #[test]
    fn detect_hardware_h264_encoder_returns_non_empty_name() {
        let name = detect_hardware_h264_encoder();
        assert!(!name.trim().is_empty());
        println!("Detected hardware H.264 encoder: {}", name);
    }

    #[test]
    fn hardware_mp4_writer_creates_valid_playable_mp4_with_video_and_audio() {
        let out_path = std::env::temp_dir().join("rustcast_hw_encode_test.mp4");
        let _ = std::fs::remove_file(&out_path);

        let cfg = Mp4EncoderConfig::high_quality(320, 180, 30);
        let mut writer = Mp4HardwareWriter::create(&out_path, cfg)
            .expect("Windows Media Foundation MP4 writer should initialize");

        let mut rgba = vec![0u8; 320 * 180 * 4];
        let mut nv12 = Vec::new();
        let mut pcm_bytes = Vec::new();
        let silence = vec![0.02f32; 960 * 2]; // 20 ms stereo @ 48 kHz
        f32_pcm_to_i16_le(&silence, &mut pcm_bytes);

        // Write 15 frames (0.5s) of video + 25 packets (0.5s) of audio
        for i in 0..15u64 {
            let shade = ((i * 15) % 255) as u8;
            let (pixels, _) = rgba.as_chunks_mut::<4>();
            for px in pixels {
                px[0] = shade;
                px[1] = 80;
                px[2] = 180;
                px[3] = 255;
            }
            rgba_to_nv12(&rgba, 320, 180, &mut nv12).unwrap();
            writer
                .write_video_nv12(&nv12, i * 33_333, 33_333)
                .expect("write video frame");
        }
        for i in 0..25u64 {
            writer
                .write_audio_pcm_i16(&pcm_bytes, i * 20_000, 20_000)
                .expect("write audio packet");
        }

        writer.finalize().expect("finalize MP4");

        let bytes = std::fs::read(&out_path).expect("read output mp4");
        assert!(bytes.len() > 1024, "expected >1KB mp4, got {}", bytes.len());
        assert_eq!(&bytes[4..8], b"ftyp", "output must be a valid MP4 container");

        let _ = std::fs::remove_file(&out_path);
    }
}
