//! Zero-extra-GPU multi-stream RTMP/RTMPS fan-out engine.
//!
//! Architecture:
//! - ONE shared hardware `LiveH264Encoder` + `LiveAacEncoder` worker encodes each frame/audio packet once.
//! - Encoded FLV video/audio payloads are wrapped in `Bytes` (cheap atomic ref-count clone) and
//!   fanned out to N independent per-target RTMP/RTMPS (`TcpStream` or Windows Schannel TLS)
//!   publisher threads.
//! - Each target has its own bounded queue and auto-reconnect loop so a slow or dropped ingest
//!   server never stalls the encoder, other platforms, or the game.

use crate::OutputError;
use bytes::{BufMut, Bytes, BytesMut};
use native_tls::{TlsConnector, TlsStream};
use rml_rtmp::handshake::{Handshake, HandshakeProcessResult, PeerType};
use rml_rtmp::sessions::{
    ClientSession, ClientSessionConfig, ClientSessionEvent, ClientSessionResult,
    PublishRequestType, StreamMetadata,
};
use rml_rtmp::time::RtmpTimestamp;
use rustcast_core::{CanvasTarget, MixedAudioPacket};
use rustcast_encode::{
    LiveAacEncoder, LiveH264Encoder, Mp4EncoderConfig, annex_b_to_avcc_into,
    build_aac_audio_specific_config, build_avc_decoder_config, extract_sps_pps, f32_pcm_to_i16_le,
    lower_current_thread_priority, rgba_to_nv12,
};
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Maximum supported built-in anti-stream-snipe delay (5 minutes).
pub const MAX_STREAM_DELAY_SECS: u32 = 300;

/// Supported RTMP/RTMPS streaming platforms with built-in ingest presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamPlatform {
    Twitch,
    TikTok,
    YouTube,
    Kick,
    Custom,
}

impl StreamPlatform {
    pub const ALL: [Self; 5] = [
        Self::Twitch,
        Self::TikTok,
        Self::YouTube,
        Self::Kick,
        Self::Custom,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Twitch => "Twitch",
            Self::TikTok => "TikTok",
            Self::YouTube => "YouTube",
            Self::Kick => "Kick",
            Self::Custom => "Custom RTMP",
        }
    }

    pub fn short_code(self) -> &'static str {
        match self {
            Self::Twitch => "TW",
            Self::TikTok => "TT",
            Self::YouTube => "YT",
            Self::Kick => "KK",
            Self::Custom => "RT",
        }
    }

    pub fn default_ingest_url(self) -> &'static str {
        match self {
            Self::Twitch => "rtmp://live.twitch.tv/app",
            Self::TikTok => "rtmps://push-rtmp-l11-va01.tiktokcdn.com/game",
            Self::YouTube => "rtmp://a.rtmp.youtube.com/live2",
            Self::Kick => "rtmps://fa723fc1b171.global-contribute.live-video.net/app",
            Self::Custom => "rtmp://127.0.0.1:1935/live",
        }
    }

    /// Default broadcast canvas for each platform (TikTok defaults to 9:16 Vertical; others 16:9 Landscape).
    pub fn default_canvas(self) -> CanvasTarget {
        match self {
            Self::TikTok => CanvasTarget::Vertical,
            Self::Twitch | Self::YouTube | Self::Kick | Self::Custom => CanvasTarget::Landscape,
        }
    }
}

/// Configuration for one RTMP/RTMPS streaming destination.
#[derive(Debug, Clone)]
pub struct StreamTarget {
    pub id: u64,
    pub platform: StreamPlatform,
    pub name: String,
    pub ingest_url: String,
    pub stream_key: String,
    pub enabled: bool,
    pub canvas: CanvasTarget,
}

/// Live connection state of a single streaming destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetState {
    Idle,
    /// Holding compressed H.264/AAC packets in RAM before going live (anti-stream-snipe delay).
    BufferingDelay { remaining_secs: u32, total_secs: u32 },
    Connecting,
    Live,
    Reconnecting(String),
    Error(String),
}

/// Snapshot telemetry for one active streaming target.
#[derive(Debug, Clone)]
pub struct TargetTelemetry {
    pub id: u64,
    pub name: String,
    pub platform: StreamPlatform,
    pub state: TargetState,
    pub bitrate_kbps: f32,
    pub bytes_sent: u64,
    pub video_frames_sent: u64,
    pub dropped_packets: u64,
}

/// Aggregate telemetry for an active multi-stream session.
#[derive(Debug, Clone)]
pub struct MultiStreamStats {
    pub encoder_name: String,
    pub elapsed_secs: f32,
    pub encoded_video_frames: u64,
    pub dropped_encoder_frames: u64,
    pub delay_secs: u32,
    pub delay_buffered_secs: f32,
    pub delay_ram_mb: f32,
    pub targets: Vec<TargetTelemetry>,
}

/// Parsed RTMP/RTMPS endpoint components.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRtmpEndpoint {
    pub tls: bool,
    pub host: String,
    pub port: u16,
    pub app: String,
    pub stream_key: String,
    pub tc_url: String,
}

/// Parses an RTMP or RTMPS ingest URL + stream key into host, port, app, and tcUrl.
pub fn parse_rtmp_url(ingest_url: &str, stream_key: &str) -> Result<ParsedRtmpEndpoint, OutputError> {
    let url = ingest_url.trim().trim_end_matches('/');
    let key = stream_key.trim();
    if key.is_empty() {
        return Err(OutputError::Rtmp("stream key cannot be empty".to_owned()));
    }

    let (tls, scheme, rest, default_port) = if let Some(r) = url.strip_prefix("rtmps://") {
        (true, "rtmps", r, 443u16)
    } else if let Some(r) = url.strip_prefix("rtmp://") {
        (false, "rtmp", r, 1935u16)
    } else {
        return Err(OutputError::Rtmp(
            "ingest URL must start with rtmp:// or rtmps://".to_owned(),
        ));
    };

    let (authority, app_part) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx + 1..].trim_matches('/')),
        None => (rest, "live"),
    };

    if authority.is_empty() {
        return Err(OutputError::Rtmp("missing host in ingest URL".to_owned()));
    }

    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p_str)) if !h.is_empty() => {
            let p = p_str
                .parse::<u16>()
                .map_err(|_| OutputError::Rtmp(format!("invalid port in URL: {p_str}")))?;
            (h.to_owned(), p)
        }
        _ => (authority.to_owned(), default_port),
    };

    let app = if app_part.is_empty() {
        "live".to_owned()
    } else {
        app_part.to_owned()
    };

    let tc_url = if port == default_port {
        format!("{scheme}://{host}/{app}")
    } else {
        format!("{scheme}://{host}:{port}/{app}")
    };

    Ok(ParsedRtmpEndpoint {
        tls,
        host,
        port,
        app,
        stream_key: key.to_owned(),
        tc_url,
    })
}

/// Builds the FLV VideoData payload for an AVC sequence header (`AVCDecoderConfigurationRecord`).
pub fn build_flv_video_seq_header(avc_config: &[u8]) -> Bytes {
    let mut buf = BytesMut::with_capacity(5 + avc_config.len());
    buf.put_u8(0x17); // Keyframe (1) | AVC (7)
    buf.put_u8(0x00); // AVCPacketType = Sequence Header
    buf.put_u8(0x00); // CompositionTime (24-bit signed = 0)
    buf.put_u8(0x00);
    buf.put_u8(0x00);
    buf.put_slice(avc_config);
    buf.freeze()
}

/// Builds the FLV VideoData payload for one AVCC H.264 access unit.
pub fn build_flv_video_frame(avcc: &[u8], is_keyframe: bool) -> Bytes {
    let mut buf = BytesMut::with_capacity(5 + avcc.len());
    buf.put_u8(if is_keyframe { 0x17 } else { 0x27 }); // Keyframe/Inter | AVC (7)
    buf.put_u8(0x01); // AVCPacketType = NALU
    buf.put_u8(0x00); // CompositionTime = 0 (no B-frames in low-latency stream)
    buf.put_u8(0x00);
    buf.put_u8(0x00);
    buf.put_slice(avcc);
    buf.freeze()
}

/// Builds the FLV AudioData payload for an AAC sequence header (`AudioSpecificConfig`).
pub fn build_flv_audio_seq_header(audio_specific_config: [u8; 2]) -> Bytes {
    Bytes::copy_from_slice(&[
        0xAF, // AAC (10) | 44kHz flag (3) | 16-bit (1) | Stereo (1)
        0x00, // AACPacketType = Sequence Header
        audio_specific_config[0],
        audio_specific_config[1],
    ])
}

/// Builds the FLV AudioData payload for one raw AAC-LC frame.
pub fn build_flv_audio_frame(raw_aac: &[u8]) -> Bytes {
    let mut buf = BytesMut::with_capacity(2 + raw_aac.len());
    buf.put_u8(0xAF);
    buf.put_u8(0x01); // AACPacketType = Raw
    buf.put_slice(raw_aac);
    buf.freeze()
}

enum RtmpTransport {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl RtmpTransport {
    fn connect(ep: &ParsedRtmpEndpoint) -> Result<Self, OutputError> {
        let addr_str = format!("{}:{}", ep.host, ep.port);
        let addr = addr_str
            .to_socket_addrs()
            .map_err(|e| OutputError::Rtmp(format!("DNS resolve failed for {addr_str}: {e}")))?
            .next()
            .ok_or_else(|| OutputError::Rtmp(format!("no address found for {addr_str}")))?;

        let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(6))
            .map_err(|e| OutputError::Rtmp(format!("TCP connect failed ({addr_str}): {e}")))?;
        let _ = tcp.set_nodelay(true);
        let _ = tcp.set_write_timeout(Some(Duration::from_secs(5)));
        let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));

        if ep.tls {
            let connector = TlsConnector::new()
                .map_err(|e| OutputError::Rtmp(format!("TLS init failed: {e}")))?;
            let tls_stream = connector
                .connect(&ep.host, tcp)
                .map_err(|e| OutputError::Rtmp(format!("TLS handshake failed: {e}")))?;
            Ok(Self::Tls(Box::new(tls_stream)))
        } else {
            Ok(Self::Plain(tcp))
        }
    }

    fn set_read_timeout(&self, dur: Option<Duration>) {
        match self {
            Self::Plain(s) => {
                let _ = s.set_read_timeout(dur);
            }
            Self::Tls(s) => {
                let _ = s.get_ref().set_read_timeout(dur);
            }
        }
    }
}

impl Read for RtmpTransport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for RtmpTransport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}

#[derive(Clone)]
enum FanoutPacket {
    VideoSeqHeader(Bytes),
    AudioSeqHeader(Bytes),
    Video {
        timestamp_ms: u32,
        is_keyframe: bool,
        seq_header: Option<Bytes>,
        flv_data: Bytes,
    },
    Audio {
        timestamp_ms: u32,
        flv_data: Bytes,
    },
}

impl FanoutPacket {
    fn payload_bytes(&self) -> usize {
        match self {
            Self::VideoSeqHeader(b) | Self::AudioSeqHeader(b) => b.len(),
            Self::Video {
                seq_header,
                flv_data,
                ..
            } => flv_data.len() + seq_header.as_ref().map_or(0, |b| b.len()),
            Self::Audio { flv_data, .. } => flv_data.len(),
        }
    }
}

/// Zero-copy compressed packet FIFO that holds encoded H.264 + AAC packets in RAM for an exact
/// anti-stream-snipe delay without adding a single millisecond of in-game input lag.
struct DelayPacketQueue {
    delay: Duration,
    queue: VecDeque<(Instant, FanoutPacket)>,
    total_bytes: usize,
}

impl DelayPacketQueue {
    fn new(delay_secs: u32) -> Self {
        Self {
            delay: Duration::from_secs(delay_secs.min(MAX_STREAM_DELAY_SECS) as u64),
            queue: VecDeque::new(),
            total_bytes: 0,
        }
    }

    fn is_enabled(&self) -> bool {
        !self.delay.is_zero()
    }

    fn push(&mut self, now: Instant, pkt: FanoutPacket) {
        self.total_bytes = self.total_bytes.saturating_add(pkt.payload_bytes());
        self.queue.push_back((now + self.delay, pkt));
    }

    /// Pops all packets whose scheduled release instant has arrived.
    fn pop_ready(&mut self, now: Instant, out: &mut Vec<FanoutPacket>) {
        while let Some((release_at, _)) = self.queue.front() {
            if *release_at <= now {
                if let Some((_, pkt)) = self.queue.pop_front() {
                    self.total_bytes = self.total_bytes.saturating_sub(pkt.payload_bytes());
                    out.push(pkt);
                }
            } else {
                break;
            }
        }
    }

    /// Returns milliseconds remaining until the oldest queued packet releases (`0` if ready or empty).
    fn remaining_ms(&self, now: Instant) -> u64 {
        match self.queue.front() {
            Some((release_at, _)) => release_at.saturating_duration_since(now).as_millis() as u64,
            None => self.delay.as_millis() as u64,
        }
    }

    /// Approximate depth of media currently buffered in the delay FIFO (in milliseconds).
    fn buffered_ms(&self, now: Instant) -> u64 {
        if self.queue.is_empty() {
            0
        } else {
            let rem = self.remaining_ms(now);
            (self.delay.as_millis() as u64).saturating_sub(rem)
        }
    }

    fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

struct TargetSharedState {
    id: u64,
    name: String,
    platform: StreamPlatform,
    state: Mutex<TargetState>,
    bytes_sent: AtomicU64,
    video_frames_sent: AtomicU64,
    dropped_packets: AtomicU64,
    bitrate_kbps_bits: AtomicU64,
}

impl TargetSharedState {
    fn set_state(&self, new_state: TargetState) {
        if let Ok(mut guard) = self.state.lock() {
            *guard = new_state;
        }
    }

    fn snapshot(&self) -> TargetTelemetry {
        let state = self
            .state
            .lock()
            .map(|g| g.clone())
            .unwrap_or(TargetState::Idle);
        let kbps = f64::from_bits(self.bitrate_kbps_bits.load(Ordering::Relaxed)) as f32;
        TargetTelemetry {
            id: self.id,
            name: self.name.clone(),
            platform: self.platform,
            state,
            bitrate_kbps: kbps,
            bytes_sent: self.bytes_sent.load(Ordering::Relaxed),
            video_frames_sent: self.video_frames_sent.load(Ordering::Relaxed),
            dropped_packets: self.dropped_packets.load(Ordering::Relaxed),
        }
    }
}

struct VideoFrameJob {
    width: u32,
    height: u32,
    pts_us: u64,
    is_nv12: bool,
    pixels: Vec<u8>,
}

/// Active multi-stream session: 1 hardware encoder feeding N independent RTMP/RTMPS publishers.
pub struct MultiStreamSession {
    started_at: Instant,
    encoder_name: String,
    delay_secs: u32,
    video_tx: Option<SyncSender<VideoFrameJob>>,
    /// Recycled 8 MB RGBA frame pool returned by the encoder thread -> 0 heap allocs/sec at 1080p60!
    recycle_rx: Receiver<Vec<u8>>,
    recycle_tx: SyncSender<Vec<u8>>,
    stop_flag: Arc<AtomicBool>,
    encoded_video_frames: Arc<AtomicU64>,
    dropped_encoder_frames: Arc<AtomicU64>,
    delay_buffered_ms: Arc<AtomicU64>,
    delay_ram_bytes: Arc<AtomicU64>,
    target_states: Vec<Arc<TargetSharedState>>,
    encoder_worker: Option<JoinHandle<()>>,
    target_workers: Vec<JoinHandle<()>>,
}

impl MultiStreamSession {
    /// Starts encoding once and fanning out to all enabled `targets` with an optional
    /// built-in compressed-packet stream delay (`0..=300` seconds).
    pub fn start(
        targets: Vec<StreamTarget>,
        config: Mp4EncoderConfig,
        audio_rx: Option<Receiver<MixedAudioPacket>>,
        delay_secs: u32,
    ) -> Result<Self, OutputError> {
        let delay_secs = delay_secs.min(MAX_STREAM_DELAY_SECS);
        let enabled_targets: Vec<StreamTarget> =
            targets.into_iter().filter(|t| t.enabled).collect();
        if enabled_targets.is_empty() {
            return Err(OutputError::Rtmp(
                "enable at least one stream destination in Settings before going live".to_owned(),
            ));
        }

        // Validate all target URLs & stream keys upfront before starting encoder/threads.
        let mut parsed_targets = Vec::with_capacity(enabled_targets.len());
        for t in enabled_targets {
            let ep = parse_rtmp_url(&t.ingest_url, &t.stream_key)
                .map_err(|e| OutputError::Rtmp(format!("{}: {e}", t.name)))?;
            parsed_targets.push((t, ep));
        }

        let stop_flag = Arc::new(AtomicBool::new(false));
        let force_keyframe_flag = Arc::new(AtomicBool::new(true));
        let delay_ready_flag = Arc::new(AtomicBool::new(delay_secs == 0));
        let delay_remaining_ms = Arc::new(AtomicU64::new((delay_secs as u64) * 1000));
        let delay_buffered_ms = Arc::new(AtomicU64::new(0));
        let delay_ram_bytes = Arc::new(AtomicU64::new(0));
        let encoded_video_frames = Arc::new(AtomicU64::new(0));
        let dropped_encoder_frames = Arc::new(AtomicU64::new(0));

        // Spawn one publisher thread per enabled target
        let mut target_senders: Vec<(SyncSender<FanoutPacket>, Arc<TargetSharedState>)> =
            Vec::with_capacity(parsed_targets.len());
        let mut target_states = Vec::with_capacity(parsed_targets.len());
        let mut target_workers = Vec::with_capacity(parsed_targets.len());

        let metadata = StreamMetadata {
            video_width: Some(config.width),
            video_height: Some(config.height),
            video_codec_id: Some(7), // H.264 / AVC
            video_frame_rate: Some(config.fps as f32),
            video_bitrate_kbps: Some(config.video_bitrate_bps / 1000),
            audio_codec_id: Some(10), // AAC
            audio_bitrate_kbps: Some(config.audio_bitrate_bps / 1000),
            audio_sample_rate: Some(config.audio_sample_rate),
            audio_channels: Some(config.audio_channels as u32),
            audio_is_stereo: Some(config.audio_channels >= 2),
            encoder: Some("VantaCast Native Hardware RTMP".to_owned()),
        };

        for (target, endpoint) in parsed_targets {
            let (tx, rx) = mpsc::sync_channel::<FanoutPacket>(240);
            let initial_state = if delay_secs > 0 {
                TargetState::BufferingDelay {
                    remaining_secs: delay_secs,
                    total_secs: delay_secs,
                }
            } else {
                TargetState::Connecting
            };
            let shared = Arc::new(TargetSharedState {
                id: target.id,
                name: target.name.clone(),
                platform: target.platform,
                state: Mutex::new(initial_state),
                bytes_sent: AtomicU64::new(0),
                video_frames_sent: AtomicU64::new(0),
                dropped_packets: AtomicU64::new(0),
                bitrate_kbps_bits: AtomicU64::new(0.0f64.to_bits()),
            });
            target_senders.push((tx, Arc::clone(&shared)));
            target_states.push(Arc::clone(&shared));

            let stop_bg = Arc::clone(&stop_flag);
            let kf_bg = Arc::clone(&force_keyframe_flag);
            let delay_ready_bg = Arc::clone(&delay_ready_flag);
            let delay_rem_bg = Arc::clone(&delay_remaining_ms);
            let meta_bg = metadata.clone();
            let worker_name = format!("rustcast-rtmp-{}", target.id);
            let handle = thread::Builder::new()
                .name(worker_name)
                .spawn(move || {
                    lower_current_thread_priority();
                    run_rtmp_target_loop(
                        endpoint,
                        meta_bg,
                        rx,
                        stop_bg,
                        kf_bg,
                        delay_ready_bg,
                        delay_rem_bg,
                        delay_secs,
                        shared,
                    );
                })
                .map_err(|e| OutputError::Thread(e.to_string()))?;
            target_workers.push(handle);
        }

        // Spawn the SINGLE shared encoder worker with recycled RGBA frame buffer pool
        let (video_tx, video_rx) = mpsc::sync_channel::<VideoFrameJob>(4);
        let (recycle_tx, recycle_rx) = mpsc::sync_channel::<Vec<u8>>(6);
        let recycle_enc = recycle_tx.clone();
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<String, OutputError>>(1);
        let stop_enc = Arc::clone(&stop_flag);
        let kf_enc = Arc::clone(&force_keyframe_flag);
        let delay_ready_enc = Arc::clone(&delay_ready_flag);
        let delay_rem_enc = Arc::clone(&delay_remaining_ms);
        let delay_buf_enc = Arc::clone(&delay_buffered_ms);
        let delay_ram_enc = Arc::clone(&delay_ram_bytes);
        let vf_enc = Arc::clone(&encoded_video_frames);

        let encoder_worker = thread::Builder::new()
            .name("rustcast-multistream-encoder".to_owned())
            .spawn(move || {
                let mut h264 = match LiveH264Encoder::create(config) {
                    Ok(enc) => enc,
                    Err(e) => {
                        let _ = init_tx.send(Err(OutputError::Encode(e.to_string())));
                        return;
                    }
                };
                let mut aac = match LiveAacEncoder::create(
                    config.audio_sample_rate,
                    config.audio_channels,
                    config.audio_bitrate_bps,
                ) {
                    Ok(enc) => enc,
                    Err(e) => {
                        let _ = init_tx.send(Err(OutputError::Encode(e.to_string())));
                        return;
                    }
                };

                let enc_name = h264.encoder_name().to_owned();
                let _ = init_tx.send(Ok(enc_name));

                let aac_seq = build_flv_audio_seq_header(build_aac_audio_specific_config(
                    config.audio_sample_rate,
                    config.audio_channels,
                ));
                broadcast_packet(
                    &target_senders,
                    FanoutPacket::AudioSeqHeader(aac_seq.clone()),
                );

                let frame_dur_us = 1_000_000u64 / (config.fps.max(1) as u64);
                let mut nv12_buf = Vec::new();
                let mut pcm_buf = Vec::new();
                let mut avcc_scratch = Vec::with_capacity(128 * 1024);
                let mut base_pts_us: Option<u64> = None;
                let mut last_avc_seq: Option<Bytes> = None;
                let mut delay_fifo = DelayPacketQueue::new(delay_secs);
                let mut ready_batch: Vec<FanoutPacket> = Vec::with_capacity(32);

                let emit_or_queue = |fifo: &mut DelayPacketQueue,
                                     now: Instant,
                                     pkt: FanoutPacket,
                                     senders: &[(SyncSender<FanoutPacket>, Arc<TargetSharedState>)]| {
                    if fifo.is_enabled() {
                        fifo.push(now, pkt);
                    } else {
                        broadcast_packet(senders, pkt);
                    }
                };

                loop {
                    if let Some(rx) = &audio_rx {
                        while let Ok(pkt) = rx.try_recv() {
                            let origin = *base_pts_us.get_or_insert(pkt.pts_us);
                            f32_pcm_to_i16_le(&pkt.samples, &mut pcm_buf);
                            let frames = pkt.samples.len() / (pkt.channels.max(1) as usize);
                            let dur_us =
                                ((frames as u64) * 1_000_000) / (pkt.sample_rate.max(1) as u64);

                            if let Ok(encoded_pkts) =
                                aac.encode_pcm_i16(&pcm_buf, pkt.pts_us, dur_us)
                            {
                                let now = Instant::now();
                                for epkt in encoded_pkts {
                                    let ts_ms = (epkt.pts_us.saturating_sub(origin) / 1000) as u32;
                                    let flv = build_flv_audio_frame(&epkt.raw_aac);
                                    emit_or_queue(
                                        &mut delay_fifo,
                                        now,
                                        FanoutPacket::Audio {
                                            timestamp_ms: ts_ms,
                                            flv_data: flv,
                                        },
                                        &target_senders,
                                    );
                                }
                            }
                        }
                    }

                    match video_rx.recv_timeout(Duration::from_millis(12)) {
                        Ok(mut job) => {
                            if job.width != config.width || job.height != config.height {
                                job.pixels.clear();
                                let _ = recycle_enc.try_send(job.pixels);
                                continue;
                            }
                            let origin = *base_pts_us.get_or_insert(job.pts_us);
                            // Fast path: GPU already converted to NV12 -> ZERO CPU color conversion!
                            let encode_res = if job.is_nv12 {
                                // Honor on-demand keyframe requests
                                if kf_enc.swap(false, Ordering::AcqRel) {
                                    h264.request_keyframe();
                                }
                                let res = h264.encode_nv12(&job.pixels, job.pts_us, frame_dur_us);
                                job.pixels.clear();
                                let _ = recycle_enc.try_send(job.pixels);
                                res
                            } else {
                                let conv_res = rgba_to_nv12(
                                    &job.pixels,
                                    job.width,
                                    job.height,
                                    &mut nv12_buf,
                                );
                                job.pixels.clear();
                                let _ = recycle_enc.try_send(job.pixels);
                                if conv_res.is_err() {
                                    continue;
                                }
                                if kf_enc.swap(false, Ordering::AcqRel) {
                                    h264.request_keyframe();
                                }
                                h264.encode_nv12(&nv12_buf, job.pts_us, frame_dur_us)
                            };

                            if let Ok(encoded_pkts) = encode_res {
                                let now = Instant::now();
                                for epkt in encoded_pkts {
                                    if (last_avc_seq.is_none() || epkt.is_keyframe)
                                        && let Some((sps, pps)) = extract_sps_pps(&epkt.annex_b)
                                    {
                                        let cfg = build_avc_decoder_config(&sps, &pps);
                                        let seq = build_flv_video_seq_header(&cfg);
                                        last_avc_seq = Some(seq.clone());
                                        broadcast_packet(
                                            &target_senders,
                                            FanoutPacket::VideoSeqHeader(seq),
                                        );
                                    }

                                    annex_b_to_avcc_into(&epkt.annex_b, &mut avcc_scratch);
                                    if avcc_scratch.is_empty() {
                                        continue;
                                    }
                                    let ts_ms = (epkt.pts_us.saturating_sub(origin) / 1000) as u32;
                                    let flv = build_flv_video_frame(&avcc_scratch, epkt.is_keyframe);
                                    emit_or_queue(
                                        &mut delay_fifo,
                                        now,
                                        FanoutPacket::Video {
                                            timestamp_ms: ts_ms,
                                            is_keyframe: epkt.is_keyframe,
                                            seq_header: if epkt.is_keyframe {
                                                last_avc_seq.clone()
                                            } else {
                                                None
                                            },
                                            flv_data: flv,
                                        },
                                        &target_senders,
                                    );
                                    vf_enc.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if stop_enc.load(Ordering::Acquire) {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }

                    // Service compressed delay FIFO on every loop tick
                    if delay_fifo.is_enabled() {
                        let now = Instant::now();
                        let rem_ms = delay_fifo.remaining_ms(now);
                        delay_rem_enc.store(rem_ms, Ordering::Relaxed);
                        delay_buf_enc.store(delay_fifo.buffered_ms(now), Ordering::Relaxed);
                        delay_ram_enc.store(delay_fifo.total_bytes() as u64, Ordering::Relaxed);

                        // Wake RTMP target threads ~1.5s before first delayed packet pops so TCP/TLS
                        // handshake completes right as the first delayed IDR keyframe arrives!
                        if !delay_ready_enc.load(Ordering::Acquire) && rem_ms <= 1500 {
                            if let Some(vseq) = &last_avc_seq {
                                broadcast_packet(
                                    &target_senders,
                                    FanoutPacket::VideoSeqHeader(vseq.clone()),
                                );
                            }
                            broadcast_packet(
                                &target_senders,
                                FanoutPacket::AudioSeqHeader(aac_seq.clone()),
                            );
                            delay_ready_enc.store(true, Ordering::Release);
                        }

                        ready_batch.clear();
                        delay_fifo.pop_ready(now, &mut ready_batch);
                        for pkt in ready_batch.drain(..) {
                            broadcast_packet(&target_senders, pkt);
                        }
                    }
                }
            })
            .map_err(|e| OutputError::Thread(e.to_string()))?;

        let encoder_name = match init_rx.recv() {
            Ok(Ok(name)) => name,
            Ok(Err(e)) => {
                stop_flag.store(true, Ordering::Release);
                let _ = encoder_worker.join();
                for w in target_workers {
                    let _ = w.join();
                }
                return Err(e);
            }
            Err(_) => {
                stop_flag.store(true, Ordering::Release);
                let _ = encoder_worker.join();
                for w in target_workers {
                    let _ = w.join();
                }
                return Err(OutputError::Thread(
                    "multi-stream encoder exited during startup".to_owned(),
                ));
            }
        };

        Ok(Self {
            started_at: Instant::now(),
            encoder_name,
            delay_secs,
            video_tx: Some(video_tx),
            recycle_rx,
            recycle_tx,
            stop_flag,
            encoded_video_frames,
            dropped_encoder_frames,
            delay_buffered_ms,
            delay_ram_bytes,
            target_states,
            encoder_worker: Some(encoder_worker),
            target_workers,
        })
    }

    /// Submits one composited RGBA frame with ZERO per-frame heap allocations (reuses pooled buffers)
    /// and without ever blocking the caller/UI thread.
    pub fn try_submit_video_frame(&self, width: u32, height: u32, pts_us: u64, rgba: &[u8]) {
        self.submit_pixels_internal(width, height, pts_us, rgba, false);
    }

    /// Zero-CPU-conversion fast path: submits GPU-converted NV12 directly to hardware NVENC/AMF/QSV!
    pub fn try_submit_nv12_frame(&self, width: u32, height: u32, pts_us: u64, nv12: &[u8]) {
        self.submit_pixels_internal(width, height, pts_us, nv12, true);
    }

    fn submit_pixels_internal(
        &self,
        width: u32,
        height: u32,
        pts_us: u64,
        data: &[u8],
        is_nv12: bool,
    ) {
        if let Some(tx) = &self.video_tx {
            let mut buf = self
                .recycle_rx
                .try_recv()
                .unwrap_or_else(|_| Vec::with_capacity(data.len()));
            buf.clear();
            buf.extend_from_slice(data);
            let job = VideoFrameJob {
                width,
                height,
                pts_us,
                is_nv12,
                pixels: buf,
            };
            if let Err(TrySendError::Full(mut dropped)) = tx.try_send(job) {
                dropped.pixels.clear();
                let _ = self.recycle_tx.try_send(dropped.pixels);
                self.dropped_encoder_frames.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Returns a live snapshot of encoder + per-platform streaming telemetry.
    pub fn stats(&self) -> MultiStreamStats {
        MultiStreamStats {
            encoder_name: self.encoder_name.clone(),
            elapsed_secs: self.started_at.elapsed().as_secs_f32(),
            encoded_video_frames: self.encoded_video_frames.load(Ordering::Relaxed),
            dropped_encoder_frames: self.dropped_encoder_frames.load(Ordering::Relaxed),
            delay_secs: self.delay_secs,
            delay_buffered_secs: self.delay_buffered_ms.load(Ordering::Relaxed) as f32 / 1000.0,
            delay_ram_mb: self.delay_ram_bytes.load(Ordering::Relaxed) as f32
                / (1024.0 * 1024.0),
            targets: self.target_states.iter().map(|s| s.snapshot()).collect(),
        }
    }

    /// Gracefully stops encoding and disconnects all RTMP/RTMPS publishers.
    pub fn stop(mut self) {
        self.shutdown_internal();
    }

    fn shutdown_internal(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        self.video_tx.take();
        if let Some(worker) = self.encoder_worker.take() {
            let _ = worker.join();
        }
        for w in self.target_workers.drain(..) {
            let _ = w.join();
        }
    }
}

impl Drop for MultiStreamSession {
    fn drop(&mut self) {
        self.shutdown_internal();
    }
}

fn broadcast_packet(
    senders: &[(SyncSender<FanoutPacket>, Arc<TargetSharedState>)],
    pkt: FanoutPacket,
) {
    for (tx, state) in senders {
        if let Err(TrySendError::Full(_)) = tx.try_send(pkt.clone()) {
            state.dropped_packets.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_rtmp_target_loop(
    ep: ParsedRtmpEndpoint,
    metadata: StreamMetadata,
    rx: Receiver<FanoutPacket>,
    stop_flag: Arc<AtomicBool>,
    force_keyframe_flag: Arc<AtomicBool>,
    delay_ready_flag: Arc<AtomicBool>,
    delay_remaining_ms: Arc<AtomicU64>,
    delay_total_secs: u32,
    shared: Arc<TargetSharedState>,
) {
    let mut cached_video_seq: Option<Bytes> = None;
    let mut cached_audio_seq: Option<Bytes> = None;

    // Wait while compressed delay FIFO fills so Twitch/YouTube never time out an idle RTMP socket!
    while !stop_flag.load(Ordering::Acquire) && !delay_ready_flag.load(Ordering::Acquire) {
        let rem_secs = delay_remaining_ms
            .load(Ordering::Relaxed)
            .div_ceil(1000)
            .min(delay_total_secs as u64) as u32;
        shared.set_state(TargetState::BufferingDelay {
            remaining_secs: rem_secs,
            total_secs: delay_total_secs,
        });
        if let Ok(pkt) = rx.recv_timeout(Duration::from_millis(120)) {
            match pkt {
                FanoutPacket::VideoSeqHeader(b) => cached_video_seq = Some(b),
                FanoutPacket::AudioSeqHeader(b) => cached_audio_seq = Some(b),
                _ => {}
            }
        }
    }

    while !stop_flag.load(Ordering::Acquire) {
        shared.set_state(TargetState::Connecting);
        shared
            .bitrate_kbps_bits
            .store(0.0f64.to_bits(), Ordering::Relaxed);

        match run_single_rtmp_connection(
            &ep,
            &metadata,
            &rx,
            &stop_flag,
            &force_keyframe_flag,
            &shared,
            &mut cached_video_seq,
            &mut cached_audio_seq,
        ) {
            Ok(()) => break,
            Err(err) => {
                if stop_flag.load(Ordering::Acquire) {
                    break;
                }
                let msg = err.to_string();
                tracing::warn!(target = %shared.name, error = %msg, "RTMP connection dropped, retrying");
                shared.set_state(TargetState::Reconnecting(msg));
                shared
                    .bitrate_kbps_bits
                    .store(0.0f64.to_bits(), Ordering::Relaxed);

                // Wait up to 2.5 seconds before reconnecting while draining sequence headers
                let retry_until = Instant::now() + Duration::from_millis(2500);
                while Instant::now() < retry_until && !stop_flag.load(Ordering::Acquire) {
                    if let Ok(pkt) = rx.recv_timeout(Duration::from_millis(80)) {
                        match pkt {
                            FanoutPacket::VideoSeqHeader(b) => cached_video_seq = Some(b),
                            FanoutPacket::AudioSeqHeader(b) => cached_audio_seq = Some(b),
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    shared.set_state(TargetState::Idle);
}

#[allow(clippy::too_many_arguments)]
fn run_single_rtmp_connection(
    ep: &ParsedRtmpEndpoint,
    metadata: &StreamMetadata,
    rx: &Receiver<FanoutPacket>,
    stop_flag: &Arc<AtomicBool>,
    force_keyframe_flag: &Arc<AtomicBool>,
    shared: &Arc<TargetSharedState>,
    cached_video_seq: &mut Option<Bytes>,
    cached_audio_seq: &mut Option<Bytes>,
) -> Result<(), OutputError> {
    let mut transport = RtmpTransport::connect(ep)?;

    // 1. RTMP Handshake (C0+C1 -> S0+S1+S2 -> C2)
    let mut handshake = Handshake::new(PeerType::Client);
    let c0_c1 = handshake
        .generate_outbound_p0_and_p1()
        .map_err(|e| OutputError::Rtmp(format!("handshake init: {e:?}")))?;
    transport
        .write_all(&c0_c1)
        .map_err(|e| OutputError::Rtmp(format!("handshake write: {e}")))?;

    let mut read_buf = [0u8; 4096];
    let leftover = loop {
        if stop_flag.load(Ordering::Acquire) {
            return Ok(());
        }
        let n = transport
            .read(&mut read_buf)
            .map_err(|e| OutputError::Rtmp(format!("handshake read: {e}")))?;
        if n == 0 {
            return Err(OutputError::Rtmp("server closed during handshake".to_owned()));
        }
        match handshake
            .process_bytes(&read_buf[..n])
            .map_err(|e| OutputError::Rtmp(format!("handshake process: {e:?}")))?
        {
            HandshakeProcessResult::InProgress { response_bytes } => {
                if !response_bytes.is_empty() {
                    transport
                        .write_all(&response_bytes)
                        .map_err(|e| OutputError::Rtmp(format!("handshake resp: {e}")))?;
                }
            }
            HandshakeProcessResult::Completed {
                response_bytes,
                remaining_bytes,
            } => {
                if !response_bytes.is_empty() {
                    transport
                        .write_all(&response_bytes)
                        .map_err(|e| OutputError::Rtmp(format!("handshake C2: {e}")))?;
                }
                break remaining_bytes;
            }
        }
    };

    // 2. RTMP ClientSession connect -> SetChunkSize(4096) -> createStream -> publish
    let mut cfg = ClientSessionConfig::new();
    cfg.tc_url = Some(ep.tc_url.clone());
    cfg.chunk_size = 4096;
    let (mut session, init_results) = ClientSession::new(cfg)
        .map_err(|e| OutputError::Rtmp(format!("session init: {e:?}")))?;
    flush_results(&mut transport, init_results, shared)?;

    if !leftover.is_empty() {
        let res = session
            .handle_input(&leftover)
            .map_err(|e| OutputError::Rtmp(format!("post-handshake input: {e:?}")))?;
        flush_results(&mut transport, res, shared)?;
    }

    let connect_res = session
        .request_connection(ep.app.clone())
        .map_err(|e| OutputError::Rtmp(format!("request_connection: {e:?}")))?;
    flush_results(&mut transport, vec![connect_res], shared)?;

    let mut publishing = false;
    let connect_deadline = Instant::now() + Duration::from_secs(10);

    while !publishing {
        if stop_flag.load(Ordering::Acquire) {
            return Ok(());
        }
        if Instant::now() > connect_deadline {
            return Err(OutputError::Rtmp("RTMP publish negotiation timed out".to_owned()));
        }

        let n = transport
            .read(&mut read_buf)
            .map_err(|e| OutputError::Rtmp(format!("negotiation read: {e}")))?;
        if n == 0 {
            return Err(OutputError::Rtmp(
                "server closed connection during publish setup".to_owned(),
            ));
        }

        let results = session
            .handle_input(&read_buf[..n])
            .map_err(|e| OutputError::Rtmp(format!("negotiation parse: {e:?}")))?;
        for r in results {
            match r {
                ClientSessionResult::OutboundResponse(pkt) => {
                    write_packet(&mut transport, &pkt.bytes, shared)?;
                }
                ClientSessionResult::RaisedEvent(ev) => match ev {
                    ClientSessionEvent::ConnectionRequestAccepted => {
                        let pub_req = session
                            .request_publishing(ep.stream_key.clone(), PublishRequestType::Live)
                            .map_err(|e| OutputError::Rtmp(format!("request_publishing: {e:?}")))?;
                        flush_results(&mut transport, vec![pub_req], shared)?;
                    }
                    ClientSessionEvent::ConnectionRequestRejected { description } => {
                        return Err(OutputError::Rtmp(format!("connect rejected: {description}")));
                    }
                    ClientSessionEvent::PublishRequestAccepted => {
                        publishing = true;
                    }
                    ClientSessionEvent::UnhandleableOnStatusCode { code }
                        if is_fatal_on_status_code(&code) =>
                    {
                        return Err(OutputError::Rtmp(format!("stream rejected ({code})")));
                    }
                    _ => {}
                },
                ClientSessionResult::UnhandleableMessageReceived(_) => {}
            }
        }
    }

    // 3. Publish stream metadata & request an immediate fresh IDR keyframe from the encoder!
    if let Ok(meta_res) = session.publish_metadata(metadata) {
        flush_results(&mut transport, vec![meta_res], shared)?;
    }
    let _ = transport.flush();
    force_keyframe_flag.store(true, Ordering::Release);

    transport.set_read_timeout(Some(Duration::from_millis(4)));

    // Stay in Connecting until the FIRST real IDR keyframe is actually written on the wire!
    let mut sent_video_seq = false;
    let mut sent_audio_seq = false;
    let mut waiting_for_keyframe = true;
    let mut conn_origin_ms: Option<u32> = None;
    let mut last_video_ts_ms: u32 = 0;
    let mut last_audio_ts_ms: u32 = 0;

    let mut window_start = Instant::now();
    let mut window_bytes: u64 = 0;
    let mut last_read_poll = Instant::now();
    let mut last_video_sent_at = Instant::now();
    let published_at = Instant::now();

    // Drain stale buffered packets so we start cleanly from the fresh keyframe
    while let Ok(pkt) = rx.try_recv() {
        match pkt {
            FanoutPacket::VideoSeqHeader(b) => *cached_video_seq = Some(b),
            FanoutPacket::AudioSeqHeader(b) => *cached_audio_seq = Some(b),
            _ => {}
        }
    }

    loop {
        if stop_flag.load(Ordering::Acquire) {
            if let Ok(stop_res) = session.stop_publishing() {
                let _ = flush_results(&mut transport, stop_res, shared);
            }
            return Ok(());
        }

        // Service incoming RTMP pings, window ACKs, and server disconnect/reject notices every 100ms
        if last_read_poll.elapsed() >= Duration::from_millis(100) {
            last_read_poll = Instant::now();
            match transport.read(&mut read_buf) {
                Ok(0) => {
                    return Err(OutputError::Rtmp("RTMP ingest server disconnected".to_owned()));
                }
                Ok(n) => {
                    let res = session
                        .handle_input(&read_buf[..n])
                        .map_err(|e| OutputError::Rtmp(format!("server msg: {e:?}")))?;
                    for r in res {
                        match r {
                            ClientSessionResult::OutboundResponse(pkt) => {
                                window_bytes += write_packet(&mut transport, &pkt.bytes, shared)?;
                            }
                            ClientSessionResult::RaisedEvent(ev) => match ev {
                                ClientSessionEvent::ConnectionRequestRejected { description } => {
                                    return Err(OutputError::Rtmp(format!(
                                        "connection closed by server: {description}"
                                    )));
                                }
                                ClientSessionEvent::UnhandleableOnStatusCode { code }
                                    if is_fatal_on_status_code(&code) =>
                                {
                                    return Err(OutputError::Rtmp(format!(
                                        "server stopped stream ({code})"
                                    )));
                                }
                                _ => {}
                            },
                            ClientSessionResult::UnhandleableMessageReceived(_) => {}
                        }
                    }
                }
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut => {}
                Err(e) => {
                    return Err(OutputError::Rtmp(format!("socket read error: {e}")));
                }
            }
        }

        // Watchdog: never pretend to be LIVE if video frames stopped flowing!
        if !waiting_for_keyframe && last_video_sent_at.elapsed() >= Duration::from_secs(5) {
            return Err(OutputError::Rtmp(
                "video stream stalled (no frames sent for 5s)".to_owned(),
            ));
        }
        if waiting_for_keyframe && published_at.elapsed() >= Duration::from_secs(8) {
            force_keyframe_flag.store(true, Ordering::Release);
            return Err(OutputError::Rtmp(
                "timed out waiting for initial keyframe".to_owned(),
            ));
        }

        match rx.recv_timeout(Duration::from_millis(16)) {
            Ok(pkt) => match pkt {
                FanoutPacket::VideoSeqHeader(seq) => {
                    *cached_video_seq = Some(seq);
                }
                FanoutPacket::AudioSeqHeader(seq) => {
                    *cached_audio_seq = Some(seq);
                }
                FanoutPacket::Video {
                    timestamp_ms,
                    is_keyframe,
                    seq_header,
                    flv_data,
                } => {
                    if let Some(seq) = seq_header {
                        *cached_video_seq = Some(seq);
                    }
                    if waiting_for_keyframe {
                        if !is_keyframe {
                            continue;
                        }
                        let Some(vseq) = cached_video_seq.clone() else {
                            continue;
                        };
                        // Send AVC & AAC sequence headers at timestamp 0 right before first IDR keyframe!
                        if !sent_video_seq {
                            let res = session
                                .publish_video_data(vseq, RtmpTimestamp::new(0), false)
                                .map_err(|e| OutputError::Rtmp(format!("video seq: {e:?}")))?;
                            window_bytes += flush_results(&mut transport, vec![res], shared)?;
                            sent_video_seq = true;
                        }
                        if !sent_audio_seq
                            && let Some(aseq) = cached_audio_seq.clone()
                        {
                            let res = session
                                .publish_audio_data(aseq, RtmpTimestamp::new(0), false)
                                .map_err(|e| OutputError::Rtmp(format!("audio seq: {e:?}")))?;
                            window_bytes += flush_results(&mut transport, vec![res], shared)?;
                            sent_audio_seq = true;
                        }
                        conn_origin_ms = Some(timestamp_ms);
                        last_video_ts_ms = 0;
                        last_audio_ts_ms = 0;
                        waiting_for_keyframe = false;
                        shared.set_state(TargetState::Live);
                    }

                    let origin = conn_origin_ms.unwrap_or(timestamp_ms);
                    let norm_ts = timestamp_ms.saturating_sub(origin).max(last_video_ts_ms);
                    last_video_ts_ms = norm_ts;

                    let res = session
                        .publish_video_data(flv_data, RtmpTimestamp::new(norm_ts), false)
                        .map_err(|e| OutputError::Rtmp(format!("publish video: {e:?}")))?;
                    window_bytes += flush_results(&mut transport, vec![res], shared)?;
                    if is_keyframe {
                        let _ = transport.flush();
                    }
                    shared.video_frames_sent.fetch_add(1, Ordering::Relaxed);
                    last_video_sent_at = Instant::now();
                }
                FanoutPacket::Audio {
                    timestamp_ms,
                    flv_data,
                } => {
                    if waiting_for_keyframe || !sent_audio_seq {
                        continue;
                    }
                    let origin = conn_origin_ms.unwrap_or(timestamp_ms);
                    let norm_ts = timestamp_ms.saturating_sub(origin).max(last_audio_ts_ms);
                    last_audio_ts_ms = norm_ts;

                    let res = session
                        .publish_audio_data(flv_data, RtmpTimestamp::new(norm_ts), false)
                        .map_err(|e| OutputError::Rtmp(format!("publish audio: {e:?}")))?;
                    window_bytes += flush_results(&mut transport, vec![res], shared)?;
                }
            },
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
        }

        let elapsed = window_start.elapsed().as_secs_f64();
        if elapsed >= 1.0 {
            let kbps = (window_bytes as f64 * 8.0) / (elapsed * 1000.0);
            shared
                .bitrate_kbps_bits
                .store(kbps.to_bits(), Ordering::Relaxed);
            window_start = Instant::now();
            window_bytes = 0;
        }
    }
}

fn is_fatal_on_status_code(code: &str) -> bool {
    let lower = code.to_ascii_lowercase();
    lower.contains("badname")
        || lower.contains("rejected")
        || lower.contains("denied")
        || lower.contains("failed")
        || lower.contains("closed")
        || lower.contains("error")
        || lower.contains("unpublish")
}

fn write_packet(
    transport: &mut RtmpTransport,
    bytes: &[u8],
    shared: &Arc<TargetSharedState>,
) -> Result<u64, OutputError> {
    transport
        .write_all(bytes)
        .map_err(|e| OutputError::Rtmp(format!("socket write error: {e}")))?;
    let n = bytes.len() as u64;
    shared.bytes_sent.fetch_add(n, Ordering::Relaxed);
    Ok(n)
}

fn flush_results(
    transport: &mut RtmpTransport,
    results: Vec<ClientSessionResult>,
    shared: &Arc<TargetSharedState>,
) -> Result<u64, OutputError> {
    let mut written = 0u64;
    for r in results {
        if let ClientSessionResult::OutboundResponse(pkt) = r {
            written += write_packet(transport, &pkt.bytes, shared)?;
        }
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rtmp_and_rtmps_urls_with_default_and_custom_ports() {
        let tw = parse_rtmp_url("rtmp://live.twitch.tv/app/", "live_12345_secret").unwrap();
        assert!(!tw.tls);
        assert_eq!(tw.host, "live.twitch.tv");
        assert_eq!(tw.port, 1935);
        assert_eq!(tw.app, "app");
        assert_eq!(tw.stream_key, "live_12345_secret");
        assert_eq!(tw.tc_url, "rtmp://live.twitch.tv/app");

        let tt = parse_rtmp_url(
            "rtmps://push-rtmp-l11-va01.tiktokcdn.com/game",
            "stream-key-999",
        )
        .unwrap();
        assert!(tt.tls);
        assert_eq!(tt.host, "push-rtmp-l11-va01.tiktokcdn.com");
        assert_eq!(tt.port, 443);
        assert_eq!(tt.app, "game");
        assert_eq!(tt.tc_url, "rtmps://push-rtmp-l11-va01.tiktokcdn.com/game");

        let custom = parse_rtmp_url("rtmp://127.0.0.1:1936/custom/live", "abc").unwrap();
        assert_eq!(custom.port, 1936);
        assert_eq!(custom.app, "custom/live");
        assert_eq!(custom.tc_url, "rtmp://127.0.0.1:1936/custom/live");
    }

    #[test]
    fn rejects_empty_key_or_invalid_scheme() {
        assert!(parse_rtmp_url("rtmp://live.twitch.tv/app", "   ").is_err());
        assert!(parse_rtmp_url("https://live.twitch.tv/app", "key").is_err());
    }

    #[test]
    fn builds_valid_flv_video_and_audio_tags() {
        let vseq = build_flv_video_seq_header(&[0x01, 0x64, 0x00, 0x2A]);
        assert_eq!(&vseq[..5], &[0x17, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(&vseq[5..], &[0x01, 0x64, 0x00, 0x2A]);

        let key = build_flv_video_frame(&[0, 0, 0, 2, 0x65, 0x88], true);
        assert_eq!(key[0], 0x17);
        assert_eq!(key[1], 0x01);

        let inter = build_flv_video_frame(&[0, 0, 0, 2, 0x41, 0x9A], false);
        assert_eq!(inter[0], 0x27);

        let aseq = build_flv_audio_seq_header([0x11, 0x90]);
        assert_eq!(&aseq[..], &[0xAF, 0x00, 0x11, 0x90]);

        let aframe = build_flv_audio_frame(&[0xDE, 0xAD]);
        assert_eq!(&aframe[..], &[0xAF, 0x01, 0xDE, 0xAD]);
    }

    #[test]
    fn delay_packet_queue_holds_and_releases_in_order_with_accurate_ram_bytes() {
        let mut fifo = DelayPacketQueue::new(15);
        assert!(fifo.is_enabled());
        let t0 = Instant::now();

        fifo.push(
            t0,
            FanoutPacket::Video {
                timestamp_ms: 0,
                is_keyframe: true,
                seq_header: Some(Bytes::from_static(&[1, 2, 3, 4])),
                flv_data: Bytes::from_static(&[0x17, 0x01, 0, 0, 0, 99]),
            },
        );
        fifo.push(
            t0 + Duration::from_secs(1),
            FanoutPacket::Audio {
                timestamp_ms: 1000,
                flv_data: Bytes::from_static(&[0xAF, 0x01, 7, 8, 9]),
            },
        );
        assert_eq!(fifo.total_bytes(), 15);

        let mut out = Vec::new();
        fifo.pop_ready(t0 + Duration::from_secs(10), &mut out);
        assert!(out.is_empty());
        assert_eq!(fifo.remaining_ms(t0 + Duration::from_secs(10)), 5000);

        fifo.pop_ready(t0 + Duration::from_secs(15), &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(fifo.total_bytes(), 5);

        fifo.pop_ready(t0 + Duration::from_secs(16), &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(fifo.total_bytes(), 0);
    }
}
