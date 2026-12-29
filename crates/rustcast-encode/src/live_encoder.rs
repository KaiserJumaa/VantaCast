//! Real-time Windows Media Foundation H.264 (NVENC/AMF/QSV hardware with sync fallback)
//! and AAC-LC packet encoders producing raw compressed packets for multi-stream RTMP/RTMPS fan-out.

use crate::EncodeError;
use crate::convert::pack_u64;
use crate::h264::is_keyframe_annex_b;
use crate::mf_writer::Mp4EncoderConfig;
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate,
    IMFMediaEventGenerator, IMFSample, IMFTransform, MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
    METransformHaveOutput, METransformNeedInput, MF_E_NO_EVENTS_AVAILABLE,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_EVENT_FLAG_NO_WAIT, MF_LOW_LATENCY,
    MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC,
    MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION, MFAudioFormat_AAC, MFAudioFormat_PCM,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Audio,
    MFMediaType_Video, MFShutdown, MFStartup, MFSTARTUP_NOSOCKET, MFTEnumEx,
    MFT_CATEGORY_AUDIO_ENCODER, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG,
    MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO,
    MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    eAVEncCommonRateControlMode_CBR,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::Variant::VARIANT;
use windows::core::Interface;

/// A single compressed H.264 Annex-B access unit ready for multi-target RTMP fan-out.
#[derive(Debug, Clone)]
pub struct EncodedVideoPacket {
    pub pts_us: u64,
    pub is_keyframe: bool,
    pub annex_b: Vec<u8>,
}

/// A single compressed raw AAC-LC frame ready for multi-target RTMP fan-out.
#[derive(Debug, Clone)]
pub struct EncodedAudioPacket {
    pub pts_us: u64,
    pub raw_aac: Vec<u8>,
}

/// Live H.264 packet encoder backed by Windows Media Foundation MFT.
pub struct LiveH264Encoder {
    mft: IMFTransform,
    codec_api: Option<ICodecAPI>,
    event_gen: Option<IMFMediaEventGenerator>,
    encoder_name: String,
    provides_samples: bool,
    output_buf_size: u32,
    reusable_out_sample: Option<IMFSample>,
    pending_input_requests: usize,
    gop_frames: u64,
    frames_submitted: u64,
    mf_started: bool,
}

impl LiveH264Encoder {
    pub fn create(config: Mp4EncoderConfig) -> Result<Self, EncodeError> {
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

        crate::lower_current_thread_priority();

        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)
                .map_err(|e| EncodeError::MediaFoundation(format!("MFStartup: {e}")))?;

            // Try hardware MFTs first, then fall back to synchronous CPU H.264 MFT if needed.
            let flag_attempts = [
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            ];

            let mut last_err = EncodeError::MediaFoundation("no H.264 MFT available".into());
            for flags in flag_attempts {
                match Self::try_init_with_flags(config, flags) {
                    Ok(enc) => return Ok(enc),
                    Err(e) => last_err = e,
                }
            }

            let _ = MFShutdown();
            Err(last_err)
        }
    }

    unsafe fn try_init_with_flags(
        config: Mp4EncoderConfig,
        flags: MFT_ENUM_FLAG,
    ) -> Result<Self, EncodeError> {
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };

        let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count: u32 = 0;
        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                flags,
                None,
                Some(&out_info),
                &mut activates_ptr,
                &mut count,
            )
            .map_err(|e| EncodeError::MediaFoundation(format!("MFTEnumEx(H264): {e}")))?;
        }

        if activates_ptr.is_null() || count == 0 {
            return Err(EncodeError::MediaFoundation("no matching H.264 MFT".into()));
        }

        let mut activates = Vec::with_capacity(count as usize);
        unsafe {
            let slice = std::slice::from_raw_parts_mut(activates_ptr, count as usize);
            for slot in slice.iter_mut() {
                if let Some(a) = slot.take() {
                    activates.push(a);
                }
            }
            CoTaskMemFree(Some(activates_ptr.cast()));
        }

        let mut last_err = EncodeError::MediaFoundation("failed to configure H.264 MFT".into());
        for act in activates {
            let name = read_friendly_name(&act).unwrap_or_else(|| "H.264 MFT".to_owned());
            match unsafe { Self::configure_mft(&act, &name, config) } {
                Ok(enc) => return Ok(enc),
                Err(e) => last_err = e,
            }
        }

        Err(last_err)
    }

    unsafe fn configure_mft(
        act: &IMFActivate,
        name: &str,
        config: Mp4EncoderConfig,
    ) -> Result<Self, EncodeError> {
        let mft: IMFTransform = unsafe {
            act.ActivateObject()
                .map_err(|e| EncodeError::MediaFoundation(format!("ActivateObject({name}): {e}")))?
        };

        let mut event_gen = None;
        if let Ok(attrs) = unsafe { mft.GetAttributes() } {
            let is_async = unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) } != 0;
            if is_async {
                unsafe {
                    attrs
                        .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                        .map_err(|e| EncodeError::MediaFoundation(format!("async unlock: {e}")))?;
                }
                event_gen = mft.cast::<IMFMediaEventGenerator>().ok();
            }
            let _ = unsafe { attrs.SetUINT32(&MF_LOW_LATENCY, 1) };
        }

        // Configure output type (H.264)
        let out_type = unsafe { MFCreateMediaType() }
            .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
        unsafe {
            out_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
            out_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
            out_type
                .SetUINT32(&MF_MT_AVG_BITRATE, config.video_bitrate_bps)
                .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
            out_type
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
            out_type
                .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(config.width, config.height))
                .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
            out_type
                .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(config.fps, 1))
                .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
            let _ = out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, 100);
            mft.SetOutputType(0, &out_type, 0)
                .map_err(|e| EncodeError::MediaFoundation(format!("SetOutputType({name}): {e}")))?;
        }

        // Configure input type (NV12)
        let in_type = unsafe { MFCreateMediaType() }
            .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
        unsafe {
            in_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
            in_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
                .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
            in_type
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
            in_type
                .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(config.width, config.height))
                .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
            in_type
                .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(config.fps, 1))
                .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
            mft.SetInputType(0, &in_type, 0)
                .map_err(|e| EncodeError::MediaFoundation(format!("SetInputType({name}): {e}")))?;
        }

        // Configure ICodecAPI for Twitch/YouTube/TikTok broadcast compliance:
        // CBR rate control, strict 2-second keyframe GOP, ZERO B-frames (DTS == PTS), low latency.
        let gop_frames = (config.fps.max(1) as u64) * 2;
        let codec_api = mft.cast::<ICodecAPI>().ok();
        if let Some(api) = &codec_api {
            unsafe {
                let cbr = VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32);
                let _ = api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &cbr);

                let br = VARIANT::from(config.video_bitrate_bps);
                let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &br);

                let gop = VARIANT::from(gop_frames as u32);
                let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &gop);

                let no_b = VARIANT::from(0u32);
                let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &no_b);

                let low_lat = VARIANT::from(true);
                let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &low_lat);
            }
        }

        let stream_info = unsafe { mft.GetOutputStreamInfo(0) }
            .map_err(|e| EncodeError::MediaFoundation(format!("GetOutputStreamInfo: {e}")))?;
        let provides_samples =
            (stream_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;
        let output_buf_size = stream_info
            .cbSize
            .max((config.width * config.height * 3) / 2);

        unsafe {
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        let reusable_out_sample = if provides_samples {
            None
        } else {
            unsafe {
                let s = MFCreateSample()
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                let b = MFCreateMemoryBuffer(output_buf_size)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                s.AddBuffer(&b)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                Some(s)
            }
        };

        Ok(Self {
            mft,
            codec_api,
            event_gen,
            encoder_name: name.to_owned(),
            provides_samples,
            output_buf_size,
            reusable_out_sample,
            pending_input_requests: 0,
            gop_frames,
            frames_submitted: 0,
            mf_started: true,
        })
    }

    pub fn encoder_name(&self) -> &str {
        &self.encoder_name
    }

    /// Requests the encoder to emit an IDR keyframe on the next encoded frame.
    pub fn request_keyframe(&mut self) {
        if let Some(api) = &self.codec_api {
            let force = VARIANT::from(1u32);
            unsafe {
                let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &force);
            }
        }
    }

    /// Encodes one NV12 video frame and returns any completed H.264 Annex-B packets.
    ///
    /// Properly preserves every `METransformNeedInput` token across frames so asynchronous
    /// hardware MFTs (NVIDIA NVENC / AMD AMF / Intel QSV) never deadlock after frame 1.
    pub fn encode_nv12(
        &mut self,
        nv12: &[u8],
        pts_us: u64,
        duration_us: u64,
    ) -> Result<Vec<EncodedVideoPacket>, EncodeError> {
        // Guarantee a strict 2-second IDR keyframe even on drivers that ignore GOPSize
        if self.frames_submitted == 0 || self.frames_submitted.is_multiple_of(self.gop_frames) {
            self.request_keyframe();
        }
        self.frames_submitted += 1;

        let sample = create_sample(nv12, pts_us, duration_us)?;
        let mut out_packets = Vec::new();

        if let Some(ev_gen) = &self.event_gen {
            // 1. Non-blocking drain of any already-queued MFT events (never drop NeedInput tokens!)
            loop {
                match unsafe { ev_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                    Ok(event) => {
                        let ev_type = unsafe { event.GetType() }.unwrap_or(0);
                        if ev_type == METransformNeedInput.0 as u32 {
                            self.pending_input_requests += 1;
                        } else if ev_type == METransformHaveOutput.0 as u32
                            && let Some((out_pts, bytes)) = pull_mft_output(
                                &self.mft,
                                self.provides_samples,
                                self.output_buf_size,
                                self.reusable_out_sample.as_ref(),
                            )?
                        {
                            let is_keyframe = is_keyframe_annex_b(&bytes);
                            out_packets.push(EncodedVideoPacket {
                                pts_us: out_pts,
                                is_keyframe,
                                annex_b: bytes,
                            });
                        }
                    }
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                    Err(e) => {
                        return Err(EncodeError::MediaFoundation(format!(
                            "GetEvent(NO_WAIT): {e}"
                        )));
                    }
                }
            }

            // 2. If no input slot is available yet, wait until the MFT asks for input
            let mut wait_guard = 0usize;
            while self.pending_input_requests == 0 && wait_guard < 32 {
                wait_guard += 1;
                let event = unsafe { ev_gen.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) }
                    .map_err(|e| EncodeError::MediaFoundation(format!("GetEvent: {e}")))?;
                let ev_type = unsafe { event.GetType() }
                    .map_err(|e| EncodeError::MediaFoundation(format!("GetType: {e}")))?;
                if ev_type == METransformNeedInput.0 as u32 {
                    self.pending_input_requests += 1;
                } else if ev_type == METransformHaveOutput.0 as u32
                    && let Some((out_pts, bytes)) = pull_mft_output(
                        &self.mft,
                        self.provides_samples,
                        self.output_buf_size,
                        self.reusable_out_sample.as_ref(),
                    )?
                {
                    let is_keyframe = is_keyframe_annex_b(&bytes);
                    out_packets.push(EncodedVideoPacket {
                        pts_us: out_pts,
                        is_keyframe,
                        annex_b: bytes,
                    });
                }
            }

            // 3. Consume exactly ONE NeedInput token and submit our frame
            if self.pending_input_requests > 0 {
                self.pending_input_requests -= 1;
                unsafe {
                    self.mft
                        .ProcessInput(0, &sample, 0)
                        .map_err(|e| EncodeError::MediaFoundation(format!("ProcessInput: {e}")))?;
                }
            }

            // 4. Non-blocking drain of newly produced outputs (preserving any extra NeedInput tokens!)
            loop {
                match unsafe { ev_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                    Ok(event) => {
                        let ev_type = unsafe { event.GetType() }.unwrap_or(0);
                        if ev_type == METransformNeedInput.0 as u32 {
                            self.pending_input_requests += 1;
                        } else if ev_type == METransformHaveOutput.0 as u32
                            && let Some((out_pts, bytes)) = pull_mft_output(
                                &self.mft,
                                self.provides_samples,
                                self.output_buf_size,
                                self.reusable_out_sample.as_ref(),
                            )?
                        {
                            let is_keyframe = is_keyframe_annex_b(&bytes);
                            out_packets.push(EncodedVideoPacket {
                                pts_us: out_pts,
                                is_keyframe,
                                annex_b: bytes,
                            });
                        }
                    }
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                    Err(_) => break,
                }
            }
        } else {
            // Synchronous MFT flow
            unsafe {
                self.mft
                    .ProcessInput(0, &sample, 0)
                    .map_err(|e| EncodeError::MediaFoundation(format!("ProcessInput: {e}")))?;
            }
            while let Some((out_pts, bytes)) = pull_mft_output(
                &self.mft,
                self.provides_samples,
                self.output_buf_size,
                self.reusable_out_sample.as_ref(),
            )? {
                let is_keyframe = is_keyframe_annex_b(&bytes);
                out_packets.push(EncodedVideoPacket {
                    pts_us: out_pts,
                    is_keyframe,
                    annex_b: bytes,
                });
            }
        }

        Ok(out_packets)
    }
}

impl Drop for LiveH264Encoder {
    fn drop(&mut self) {
        if self.mf_started {
            self.mf_started = false;
            unsafe {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                let _ = MFShutdown();
            }
        }
    }
}

/// Live 48 kHz stereo raw AAC-LC packet encoder backed by Windows Media Foundation AAC MFT.
pub struct LiveAacEncoder {
    mft: IMFTransform,
    provides_samples: bool,
    output_buf_size: u32,
    reusable_out_sample: Option<IMFSample>,
    mf_started: bool,
}

impl LiveAacEncoder {
    pub fn create(sample_rate: u32, channels: u16, bitrate_bps: u32) -> Result<Self, EncodeError> {
        crate::lower_current_thread_priority();

        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)
                .map_err(|e| EncodeError::MediaFoundation(format!("MFStartup(AAC): {e}")))?;

            let init = (|| -> Result<Self, EncodeError> {
                let out_info = MFT_REGISTER_TYPE_INFO {
                    guidMajorType: MFMediaType_Audio,
                    guidSubtype: MFAudioFormat_AAC,
                };
                let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
                let mut count: u32 = 0;
                MFTEnumEx(
                    MFT_CATEGORY_AUDIO_ENCODER,
                    MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                    None,
                    Some(&out_info),
                    &mut activates_ptr,
                    &mut count,
                )
                .map_err(|e| EncodeError::MediaFoundation(format!("MFTEnumEx(AAC): {e}")))?;

                if activates_ptr.is_null() || count == 0 {
                    return Err(EncodeError::MediaFoundation("no AAC MFT available".into()));
                }

                let mut first_act = None;
                let slice = std::slice::from_raw_parts_mut(activates_ptr, count as usize);
                for slot in slice.iter_mut() {
                    if let Some(a) = slot.take()
                        && first_act.is_none()
                    {
                        first_act = Some(a);
                    }
                }
                CoTaskMemFree(Some(activates_ptr.cast()));

                let act = first_act
                    .ok_or_else(|| EncodeError::MediaFoundation("empty AAC activate".into()))?;
                let mft: IMFTransform = act
                    .ActivateObject()
                    .map_err(|e| EncodeError::MediaFoundation(format!("ActivateObject(AAC): {e}")))?;

                // Input PCM 16-bit LE stereo
                let block_align = (channels as u32) * 2;
                let in_type = MFCreateMediaType()
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                in_type
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                in_type
                    .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                in_type
                    .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                in_type
                    .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                in_type
                    .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels as u32)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                in_type
                    .SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                in_type
                    .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, sample_rate * block_align)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                mft.SetInputType(0, &in_type, 0)
                    .map_err(|e| EncodeError::MediaFoundation(format!("SetInputType(AAC): {e}")))?;

                // Output raw AAC-LC (payload type 0 = raw frames for FLV/RTMP)
                let out_type = MFCreateMediaType()
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                out_type
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                out_type
                    .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                out_type
                    .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                out_type
                    .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                out_type
                    .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels as u32)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                out_type
                    .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bitrate_bps / 8)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                let _ = out_type.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0);
                mft.SetOutputType(0, &out_type, 0)
                    .map_err(|e| EncodeError::MediaFoundation(format!("SetOutputType(AAC): {e}")))?;

                let stream_info = mft
                    .GetOutputStreamInfo(0)
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                let provides_samples =
                    (stream_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;
                let output_buf_size = stream_info.cbSize.max(4096);

                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);

                let reusable_out_sample = if provides_samples {
                    None
                } else {
                    let s = MFCreateSample()
                        .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                    let b = MFCreateMemoryBuffer(output_buf_size)
                        .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                    s.AddBuffer(&b)
                        .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                    Some(s)
                };

                Ok(Self {
                    mft,
                    provides_samples,
                    output_buf_size,
                    reusable_out_sample,
                    mf_started: true,
                })
            })();

            if init.is_err() {
                let _ = MFShutdown();
            }
            init
        }
    }

    pub fn encode_pcm_i16(
        &mut self,
        pcm_bytes: &[u8],
        pts_us: u64,
        duration_us: u64,
    ) -> Result<Vec<EncodedAudioPacket>, EncodeError> {
        if pcm_bytes.is_empty() {
            return Ok(Vec::new());
        }
        let sample = create_sample(pcm_bytes, pts_us, duration_us)?;
        unsafe {
            self.mft
                .ProcessInput(0, &sample, 0)
                .map_err(|e| EncodeError::MediaFoundation(format!("AAC ProcessInput: {e}")))?;
        }
        let mut out = Vec::new();
        while let Some((out_pts, bytes)) = pull_mft_output(
            &self.mft,
            self.provides_samples,
            self.output_buf_size,
            self.reusable_out_sample.as_ref(),
        )? {
            out.push(EncodedAudioPacket {
                pts_us: out_pts,
                raw_aac: bytes,
            });
        }
        Ok(out)
    }
}

impl Drop for LiveAacEncoder {
    fn drop(&mut self) {
        if self.mf_started {
            self.mf_started = false;
            unsafe {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                let _ = MFShutdown();
            }
        }
    }
}

fn read_friendly_name(act: &IMFActivate) -> Option<String> {
    unsafe {
        let len = act.GetStringLength(&MFT_FRIENDLY_NAME_Attribute).ok()?;
        let mut buf = vec![0u16; (len as usize) + 1];
        act.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, None)
            .ok()?;
        let s = String::from_utf16_lossy(&buf[..(len as usize)]);
        (!s.trim().is_empty()).then_some(s)
    }
}

fn create_sample(bytes: &[u8], pts_us: u64, duration_us: u64) -> Result<IMFSample, EncodeError> {
    unsafe {
        let mem = MFCreateMemoryBuffer(bytes.len() as u32)
            .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        mem.Lock(&mut ptr, None, None)
            .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        mem.Unlock()
            .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
        mem.SetCurrentLength(bytes.len() as u32)
            .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;

        let sample =
            MFCreateSample().map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
        sample
            .AddBuffer(&mem)
            .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
        sample
            .SetSampleTime((pts_us as i64).saturating_mul(10))
            .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
        sample
            .SetSampleDuration((duration_us.max(1000) as i64).saturating_mul(10))
            .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
        Ok(sample)
    }
}

fn pull_mft_output(
    mft: &IMFTransform,
    provides_samples: bool,
    output_buf_size: u32,
    reusable_sample: Option<&IMFSample>,
) -> Result<Option<(u64, Vec<u8>)>, EncodeError> {
    unsafe {
        let pre_sample = if provides_samples {
            None
        } else if let Some(s) = reusable_sample {
            if let Ok(b) = s.GetBufferByIndex(0) {
                let _ = b.SetCurrentLength(0);
            }
            Some(s.clone())
        } else {
            let s = MFCreateSample().map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
            let b = MFCreateMemoryBuffer(output_buf_size)
                .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
            s.AddBuffer(&b)
                .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
            Some(s)
        };

        let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: std::mem::ManuallyDrop::new(pre_sample),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        }];
        let mut status: u32 = 0;

        let res = mft.ProcessOutput(0, &mut out_buf, &mut status);
        let sample_opt = std::mem::ManuallyDrop::into_inner(out_buf[0].pSample.clone());
        let _events_opt = std::mem::ManuallyDrop::into_inner(out_buf[0].pEvents.clone());

        match res {
            Ok(()) => {
                let Some(sample) = sample_opt else {
                    return Ok(None);
                };
                let pts_hns = sample.GetSampleTime().unwrap_or(0).max(0);
                let pts_us = (pts_hns / 10) as u64;
                let buf = sample
                    .ConvertToContiguousBuffer()
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                let mut ptr: *mut u8 = std::ptr::null_mut();
                let mut cur_len: u32 = 0;
                buf.Lock(&mut ptr, None, Some(&mut cur_len))
                    .map_err(|e| EncodeError::MediaFoundation(e.to_string()))?;
                let bytes = std::slice::from_raw_parts(ptr, cur_len as usize).to_vec();
                let _ = buf.Unlock();
                if bytes.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some((pts_us, bytes)))
                }
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
            Err(e) => Err(EncodeError::MediaFoundation(format!("ProcessOutput: {e}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::f32_pcm_to_i16_le;
    use crate::h264::extract_sps_pps;

    #[test]
    fn live_h264_encoder_sustains_150_frames_with_regular_2s_keyframes_and_no_deadlock() {
        let cfg = Mp4EncoderConfig::high_quality(1920, 1080, 60);
        let mut enc = LiveH264Encoder::create(cfg).expect("H.264 live MFT should initialize");
        println!(
            "Live H.264 MFT active: {} (async={}, codec_api={})",
            enc.encoder_name(),
            enc.event_gen.is_some(),
            enc.codec_api.is_some()
        );

        let mut nv12 = vec![128u8; 1920 * 1080 * 3 / 2];
        let mut packets = Vec::new();
        let mut keyframe_indices = Vec::new();
        let mut sps_pps_indices = Vec::new();
        for i in 0..150u64 {
            nv12[0] = ((i * 7) % 200 + 30) as u8;
            if i == 25 {
                enc.request_keyframe();
            }
            let emitted = enc
                .encode_nv12(&nv12, i * 16_667, 16_667)
                .expect("encode frame");
            for p in emitted {
                let idx = packets.len();
                if p.is_keyframe {
                    keyframe_indices.push(idx);
                }
                if extract_sps_pps(&p.annex_b).is_some() {
                    sps_pps_indices.push(idx);
                }
                packets.push(p);
            }
        }
        println!(
            "1080p60 emitted={} keyframes={:?} sps_pps={:?}",
            packets.len(),
            keyframe_indices,
            sps_pps_indices
        );

        assert!(
            packets.len() >= 130,
            "expected continuous stream without async MFT deadlock, got {} packets",
            packets.len()
        );
        assert!(
            keyframe_indices.len() >= 2,
            "expected periodic + on-demand IDR keyframes, got {:?}",
            keyframe_indices
        );
        assert!(
            !sps_pps_indices.is_empty(),
            "expected SPS/PPS headers in stream"
        );
    }

    #[test]
    fn live_aac_encoder_emits_raw_aac_frames() {
        let mut enc =
            LiveAacEncoder::create(48_000, 2, 128_000).expect("AAC MFT should initialize");
        let mut pcm = Vec::new();
        let samples = vec![0.1f32; 1024 * 2];
        f32_pcm_to_i16_le(&samples, &mut pcm);

        let mut packets = Vec::new();
        for i in 0..10u64 {
            let emitted = enc
                .encode_pcm_i16(&pcm, i * 21_333, 21_333)
                .expect("encode AAC");
            packets.extend(emitted);
        }

        assert!(!packets.is_empty(), "expected raw AAC packets");
        assert!(packets.iter().all(|p| !p.raw_aac.is_empty()));
    }
}
