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
use rustcast_core::{
    CanvasTarget, FrameConsumer, GpuSharedFrame, LayerFitMode, LayerTransform, MasterClock,
    MixedAudioPacket,
};
use rustcast_encode::{
    GpuDirectH264Encoder, GpuOverlaySpec, GpuOverlayUpload, GpuPrivacyFrame, GpuVideoRect,
    HighResTimer, LiveAacEncoder, LiveH264Encoder, Mp4EncoderConfig, annex_b_to_avcc_into,
    build_aac_audio_specific_config, build_avc_decoder_config, extract_sps_pps, f32_pcm_to_i16_le,
    is_foreground_window_in_allowlist, lower_current_thread_priority, rgba_to_nv12,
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

/// Special local-only ingest URL for Private Test Stream benchmarking:
/// runs the exact full hardware GPU-Direct VPE + NVENC + AAC + FLV pipeline without
/// broadcasting publicly, notifying followers, or creating VODs.
pub const PRIVATE_TEST_INGEST_URL: &str = "loopback://private-test";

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
/// Also accepts [`PRIVATE_TEST_INGEST_URL`] for zero-VOD private performance benchmarking.
pub fn parse_rtmp_url(ingest_url: &str, stream_key: &str) -> Result<ParsedRtmpEndpoint, OutputError> {
    let url = ingest_url.trim().trim_end_matches('/');
    let key = stream_key.trim();
    if url.eq_ignore_ascii_case(PRIVATE_TEST_INGEST_URL) {
        return Ok(ParsedRtmpEndpoint {
            tls: false,
            host: "private-test".to_owned(),
            port: 0,
            app: "loopback".to_owned(),
            stream_key: if key.is_empty() {
                "private-benchmark".to_owned()
            } else {
                key.to_owned()
            },
            tc_url: PRIVATE_TEST_INGEST_URL.to_owned(),
        });
    }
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

/// Live scene snapshot consumed by the Zero-Copy GPU-Direct streaming worker thread.
#[derive(Clone)]
pub struct GpuDirectSceneState {
    /// Active primary capture mailbox (produces DXGI shared VRAM texture handles for WGC fallback/windows).
    pub primary_capture: Option<FrameConsumer>,
    /// When the primary source is a Display Capture, enables single-device DXGI Desktop Duplication
    /// directly inside `GpuDirectH264Encoder` (0 WGC thread, 0 cross-device Flush!).
    pub dxgi_monitor_index: Option<usize>,
    /// When the primary source is a `WindowCapture` (e.g. Minecraft Forge / OpenGL), tracks its
    /// `(hwnd, title)` so if the game enters exclusive fullscreen (F11) where WGC goes black,
    /// VantaCast automatically captures its monitor via Single-Device DXGI ONLY while that game
    /// is foreground fullscreen (and immediately reverts to WindowCapture on Alt-Tab!).
    pub fullscreen_window_target: Option<(isize, String)>,
    /// When `privacy_shield_enabled` is `true`, ONLY foreground windows matching an entry in
    /// `privacy_shield_allowed` (e.g. `["VALORANT", "Discord"]`) are shown on stream; all other
    /// windows immediately display the obsidian Privacy Shield VRAM card with 0 leaked frames!
    pub privacy_shield_enabled: bool,
    pub privacy_shield_allowed: Vec<String>,
    /// Transform & fit/crop settings for the primary capture layer on this output canvas.
    pub primary_transform: LayerTransform,
    /// Ordered visible overlay placements (bottom-to-top) blended on hardware VPE.
    pub overlays: Vec<GpuOverlaySpec>,
}

impl Default for GpuDirectSceneState {
    fn default() -> Self {
        Self {
            primary_capture: None,
            dxgi_monitor_index: None,
            fullscreen_window_target: None,
            privacy_shield_enabled: false,
            privacy_shield_allowed: Vec::new(),
            primary_transform: LayerTransform::fullscreen(),
            overlays: Vec::new(),
        }
    }
}

enum GpuOverlayCommand {
    Upsert(GpuOverlayUpload),
    Remove(u64),
    SetPrivacyMedia(Vec<GpuPrivacyFrame>),
}

/// Computes exact hardware `ID3D11VideoProcessor` source & destination pixel rectangles
/// matching [`LayerTransform`]'s `Cover`, `Contain`, and `Stretch` framing, crop, zoom, and pan.
pub fn compute_vpe_rects(
    src_size: [u32; 2],
    out_size: [u32; 2],
    tf: &LayerTransform,
) -> (GpuVideoRect, GpuVideoRect) {
    let sw = src_size[0].max(2) as f32;
    let sh = src_size[1].max(2) as f32;
    let ow = out_size[0].max(2) as f32;
    let oh = out_size[1].max(2) as f32;

    let cl = tf.crop_left.clamp(0.0, 0.45);
    let cr = tf.crop_right.clamp(0.0, 0.45);
    let ct = tf.crop_top.clamp(0.0, 0.45);
    let cb = tf.crop_bottom.clamp(0.0, 0.45);
    let crop_w = (1.0 - cl - cr).max(0.05);
    let crop_h = (1.0 - ct - cb).max(0.05);

    let box_x = tf.x * ow;
    let box_y = tf.y * oh;
    let box_w = (tf.width * ow).max(2.0);
    let box_h = (tf.height * oh).max(2.0);

    let tw = sw * crop_w;
    let th = sh * crop_h;
    let src_aspect = tw / th.max(1.0);
    let dst_aspect = box_w / box_h.max(1.0);
    let zoom = tf.zoom.clamp(1.0, 3.0);
    let pan_x = tf.pan_x.clamp(0.0, 1.0);
    let pan_y = tf.pan_y.clamp(0.0, 1.0);

    let (u0, v0, u_span, v_span, dst_x, dst_y, dst_w, dst_h) = match tf.fit_mode {
        LayerFitMode::Stretch => {
            let us = crop_w / zoom;
            let vs = crop_h / zoom;
            (
                cl + (crop_w - us) * pan_x,
                ct + (crop_h - vs) * pan_y,
                us,
                vs,
                box_x,
                box_y,
                box_w,
                box_h,
            )
        }
        LayerFitMode::Cover => {
            let (base_u, base_v) = if src_aspect > dst_aspect {
                (crop_w * (dst_aspect / src_aspect), crop_h)
            } else {
                (crop_w, crop_h * (src_aspect / dst_aspect))
            };
            let us = base_u / zoom;
            let vs = base_v / zoom;
            (
                cl + (crop_w - us) * pan_x,
                ct + (crop_h - vs) * pan_y,
                us,
                vs,
                box_x,
                box_y,
                box_w,
                box_h,
            )
        }
        LayerFitMode::Contain => {
            let (fit_w, fit_h) = if src_aspect > dst_aspect {
                (box_w, (box_w / src_aspect).max(2.0))
            } else {
                ((box_h * src_aspect).max(2.0), box_h)
            };
            let dx = box_x + (box_w - fit_w) * 0.5;
            let dy = box_y + (box_h - fit_h) * 0.5;
            let us = crop_w / zoom;
            let vs = crop_h / zoom;
            (
                cl + (crop_w - us) * pan_x,
                ct + (crop_h - vs) * pan_y,
                us,
                vs,
                dx,
                dy,
                fit_w,
                fit_h,
            )
        }
    };

    let mut sx0 = u0 * sw;
    let mut sy0 = v0 * sh;
    let mut sx1 = (u0 + u_span) * sw;
    let mut sy1 = (v0 + v_span) * sh;

    let mut dx0 = dst_x;
    let mut dy0 = dst_y;
    let mut dx1 = dst_x + dst_w;
    let mut dy1 = dst_y + dst_h;

    // Proportionally clip if the user dragged the layer partially off-screen
    if dx1 > dx0 && dy1 > dy0 {
        if dx0 < 0.0 {
            let frac = (-dx0 / (dx1 - dx0)).clamp(0.0, 0.99);
            sx0 += (sx1 - sx0) * frac;
            dx0 = 0.0;
        }
        if dx1 > ow {
            let frac = ((dx1 - ow) / (dx1 - dx0)).clamp(0.0, 0.99);
            sx1 -= (sx1 - sx0) * frac;
            dx1 = ow;
        }
        if dy0 < 0.0 {
            let frac = (-dy0 / (dy1 - dy0)).clamp(0.0, 0.99);
            sy0 += (sy1 - sy0) * frac;
            dy0 = 0.0;
        }
        if dy1 > oh {
            let frac = ((dy1 - oh) / (dy1 - dy0)).clamp(0.0, 0.99);
            sy1 -= (sy1 - sy0) * frac;
            dy1 = oh;
        }
    }

    let clamp_rect = |l: f32, t: f32, r: f32, b: f32, max_w: i32, max_h: i32| -> GpuVideoRect {
        let left = (l.round() as i32).clamp(0, (max_w - 2).max(0));
        let top = (t.round() as i32).clamp(0, (max_h - 2).max(0));
        let right = (r.round() as i32).clamp((left + 2).min(max_w), max_w);
        let bottom = (b.round() as i32).clamp((top + 2).min(max_h), max_h);
        GpuVideoRect {
            left,
            top,
            right,
            bottom,
        }
    };

    let src_rect = clamp_rect(sx0, sy0, sx1, sy1, src_size[0] as i32, src_size[1] as i32);
    let dst_rect = clamp_rect(dx0, dy0, dx1, dy1, out_size[0] as i32, out_size[1] as i32);
    (src_rect, dst_rect)
}

/// Active multi-stream session: 1 hardware encoder feeding N independent RTMP/RTMPS publishers.
pub struct MultiStreamSession {
    started_at: Instant,
    encoder_name: String,
    delay_secs: u32,
    gpu_direct: bool,
    video_tx: Option<SyncSender<VideoFrameJob>>,
    /// Recycled 8 MB RGBA frame pool returned by the encoder thread -> 0 heap allocs/sec at 1080p60!
    recycle_rx: Receiver<Vec<u8>>,
    recycle_tx: SyncSender<Vec<u8>>,
    /// Shared scene layout & capture consumer for Zero-Copy GPU-Direct sessions.
    gpu_scene: Option<Arc<Mutex<GpuDirectSceneState>>>,
    /// Monotonic version counter so the 60 Hz encode loop skips Mutex lock & clone when scene is static.
    gpu_scene_version: Arc<AtomicU64>,
    /// Overlay VRAM texture update channel (only fired when an image or web overlay changes).
    gpu_overlay_tx: Option<SyncSender<GpuOverlayCommand>>,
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
            gpu_direct: false,
            video_tx: Some(video_tx),
            recycle_rx,
            recycle_tx,
            gpu_scene: None,
            gpu_scene_version: Arc::new(AtomicU64::new(0)),
            gpu_overlay_tx: None,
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

    /// Starts a **Zero-Copy GPU-Direct** multi-stream session completely decoupled from `egui`/`wgpu`:
    /// WGC DXGI shared VRAM texture -> NVIDIA/AMD/Intel fixed-function `ID3D11VideoProcessor` (VPE
    /// scaling + overlay alpha blend + NV12) -> `IMFDXGIDeviceManager` Hardware H.264 MFT -> RTMP fanout.
    ///
    /// Achieves **0.0 MB/s PCIe pixel transfers** and **0% 3D GPU shader contention** while tabbed
    /// into Valorant! Returns `Err` cleanly if the GPU lacks D3D11-aware Hardware H.264 MFT so the
    /// caller can transparently fall back to [`MultiStreamSession::start`].
    #[allow(clippy::too_many_arguments)]
    pub fn start_gpu_direct(
        targets: Vec<StreamTarget>,
        config: Mp4EncoderConfig,
        audio_rx: Option<Receiver<MixedAudioPacket>>,
        delay_secs: u32,
        clock: MasterClock,
        initial_scene: GpuDirectSceneState,
        initial_overlays: Vec<GpuOverlayUpload>,
    ) -> Result<Self, OutputError> {
        let delay_secs = delay_secs.min(MAX_STREAM_DELAY_SECS);
        let enabled_targets: Vec<StreamTarget> =
            targets.into_iter().filter(|t| t.enabled).collect();
        if enabled_targets.is_empty() {
            return Err(OutputError::Rtmp(
                "enable at least one stream destination in Settings before going live".to_owned(),
            ));
        }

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

        let mut target_senders: Vec<(SyncSender<FanoutPacket>, Arc<TargetSharedState>)> =
            Vec::with_capacity(parsed_targets.len());
        let mut target_states = Vec::with_capacity(parsed_targets.len());
        let mut target_workers = Vec::with_capacity(parsed_targets.len());

        let metadata = StreamMetadata {
            video_width: Some(config.width),
            video_height: Some(config.height),
            video_codec_id: Some(7),
            video_frame_rate: Some(config.fps as f32),
            video_bitrate_kbps: Some(config.video_bitrate_bps / 1000),
            audio_codec_id: Some(10),
            audio_bitrate_kbps: Some(config.audio_bitrate_bps / 1000),
            audio_sample_rate: Some(config.audio_sample_rate),
            audio_channels: Some(config.audio_channels as u32),
            audio_is_stereo: Some(config.audio_channels >= 2),
            encoder: Some("VantaCast GPU-Direct Zero-Copy".to_owned()),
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
            let worker_name = format!("rustcast-rtmp-gpu-{}", target.id);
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

        let gpu_scene = Arc::new(Mutex::new(initial_scene));
        let gpu_scene_enc = Arc::clone(&gpu_scene);
        let gpu_scene_version = Arc::new(AtomicU64::new(1));
        let gpu_scene_ver_enc = Arc::clone(&gpu_scene_version);
        let (gpu_overlay_tx, gpu_overlay_rx) = mpsc::sync_channel::<GpuOverlayCommand>(32);
        let (recycle_tx, recycle_rx) = mpsc::sync_channel::<Vec<u8>>(1);
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<String, OutputError>>(1);

        let stop_enc = Arc::clone(&stop_flag);
        let kf_enc = Arc::clone(&force_keyframe_flag);
        let delay_ready_enc = Arc::clone(&delay_ready_flag);
        let delay_rem_enc = Arc::clone(&delay_remaining_ms);
        let delay_buf_enc = Arc::clone(&delay_buffered_ms);
        let delay_ram_enc = Arc::clone(&delay_ram_bytes);
        let vf_enc = Arc::clone(&encoded_video_frames);

        let encoder_worker = thread::Builder::new()
            .name("rustcast-gpu-direct-encoder".to_owned())
            .spawn(move || {
                lower_current_thread_priority();

                let mut gpu_h264 = match GpuDirectH264Encoder::create(config) {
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

                for ov in initial_overlays {
                    let _ = gpu_h264.upsert_overlay_rgba(&ov);
                }

                let enc_name = gpu_h264.encoder_name().to_owned();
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
                let frame_interval = Duration::from_micros(frame_dur_us);
                let wait_slice = frame_interval.min(Duration::from_millis(16));
                let mut pcm_buf = Vec::new();
                let mut avcc_scratch = Vec::with_capacity(128 * 1024);
                let mut base_pts_us: Option<u64> = None;
                let mut last_video_pts_us: u64 = 0;
                let mut last_avc_seq: Option<Bytes> = None;
                let mut delay_fifo = DelayPacketQueue::new(delay_secs);
                let mut ready_batch: Vec<FanoutPacket> = Vec::with_capacity(32);

                let mut active_consumer: Option<FrameConsumer> = None;
                let mut dxgi_dup_disabled = false;
                let mut dxgi_consecutive_errs: u32 = 0;
                let mut cached_scene = GpuDirectSceneState::default();
                let mut cached_scene_ver: u64 = 0;
                let mut last_seq: u64 = 0;
                let mut last_shared: Option<GpuSharedFrame> = None;
                let mut last_encode_at = Instant::now() - frame_interval;
                let mut next_frame_deadline = Instant::now();
                let hi_res_timer = HighResTimer::new();
                let sleep_accurate = |dur: Duration| {
                    if let Some(t) = &hi_res_timer {
                        t.sleep(dur);
                    } else {
                        thread::sleep(dur);
                    }
                };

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

                while !stop_enc.load(Ordering::Acquire) {
                    // 1. Apply any pending overlay VRAM texture uploads/removals (rare!)
                    while let Ok(cmd) = gpu_overlay_rx.try_recv() {
                        match cmd {
                            GpuOverlayCommand::Upsert(up) => {
                                let _ = gpu_h264.upsert_overlay_rgba(&up);
                            }
                            GpuOverlayCommand::Remove(id) => {
                                gpu_h264.remove_overlay(id);
                            }
                            GpuOverlayCommand::SetPrivacyMedia(frames) => {
                                let _ = gpu_h264.set_privacy_media(frames);
                            }
                        }
                    }

                    // 2. Drain synchronized audio packets and encode AAC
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

                    // 3. Refresh cached scene snapshot ONLY when the user actually changed layout/privacy/alerts
                    //    (0 Mutex locks & 0 heap clones per frame while playing Valorant!)
                    let latest_ver = gpu_scene_ver_enc.load(Ordering::Acquire);
                    if latest_ver != cached_scene_ver
                        && let Ok(g) = gpu_scene_enc.lock()
                    {
                        cached_scene = g.clone();
                        cached_scene_ver = latest_ver;
                    }
                    let scene = &cached_scene;

                    // Determine active Single-Device DXGI monitor:
                    // 1. DisplayCapture always uses DXGI Desktop Duplication (unless permanently unsupported).
                    // 2. WindowCapture (e.g. Minecraft OpenGL F11) automatically promotes to DXGI ONLY while
                    //    that exact game window is foreground fullscreen, and snaps back to WGC on Alt-Tab!
                    let effective_dxgi_mon: Option<usize> = if dxgi_dup_disabled {
                        None
                    } else if let Some(mon_idx) = scene.dxgi_monitor_index {
                        Some(mon_idx)
                    } else if let Some((hwnd, ref title)) = scene.fullscreen_window_target {
                        gpu_h264.fullscreen_monitor_for_window(hwnd, title)
                    } else {
                        None
                    };
                    let use_dxgi_path = effective_dxgi_mon.is_some();
                    let desired_wgc_consumer = if use_dxgi_path {
                        None
                    } else {
                        scene.primary_capture.clone()
                    };
                    let same_consumer = match (&active_consumer, &desired_wgc_consumer) {
                        (Some(a), Some(b)) => a.ptr_eq(b),
                        (None, None) => true,
                        _ => false,
                    };
                    if !same_consumer {
                        if let Some(old) = active_consumer.take() {
                            old.unregister_gpu_direct_consumer();
                        }
                        if let Some(new_c) = desired_wgc_consumer {
                            new_c.register_gpu_direct_consumer();
                            active_consumer = Some(new_c);
                        }
                        last_seq = 0;
                        last_shared = None;
                    }

                    // 4. Acquire & encode video frame (Privacy Shield OR Single-Device DXGI Dup OR WGC Shared)
                    // Uses OBS/Sunshine High-Resolution Waitable Timer pacing: sleep until exact
                    // `next_frame_deadline` FIRST, check Privacy ONCE right at boundary, then grab
                    // the freshest scanout frame with 0 ms blocking stall!
                    let encoded_video_batch: Option<(u64, Vec<rustcast_encode::EncodedVideoPacket>)> =
                        if let Some(mon_idx) = effective_dxgi_mon {
                            let now = Instant::now();
                            if next_frame_deadline > now {
                                sleep_accurate(next_frame_deadline - now);
                            }
                            let now2 = Instant::now();
                            next_frame_deadline = if now2 > next_frame_deadline + frame_interval * 2 {
                                now2 + frame_interval
                            } else {
                                next_frame_deadline + frame_interval
                            };

                            let blocked_now = scene.privacy_shield_enabled
                                && !is_foreground_window_in_allowlist(&scene.privacy_shield_allowed);
                            if blocked_now {
                                let raw_pts = clock.now_pts_us();
                                let pts_us = if last_video_pts_us == 0 {
                                    raw_pts
                                } else {
                                    raw_pts.max(last_video_pts_us.saturating_add(1000))
                                };
                                last_video_pts_us = pts_us;
                                last_encode_at = now2;
                                if kf_enc.swap(false, Ordering::AcqRel) {
                                    gpu_h264.request_keyframe();
                                }
                                gpu_h264
                                    .encode_privacy_shield(&scene.overlays, pts_us, frame_dur_us)
                                    .ok()
                                    .map(|pkts| (pts_us, pkts))
                            } else {
                                // Non-blocking 0ms acquire right on the 60 Hz boundary -> 0ms stall jitter!
                                match gpu_h264.try_acquire_dxgi_desktop(mon_idx, 0) {
                                    Ok(Some(src_sz)) => {
                                        dxgi_consecutive_errs = 0;
                                        let raw_pts = clock.now_pts_us();
                                        let pts_us = if last_video_pts_us == 0 {
                                            raw_pts
                                        } else {
                                            raw_pts.max(last_video_pts_us.saturating_add(1000))
                                        };
                                        last_video_pts_us = pts_us;
                                        last_encode_at = now2;
                                        if kf_enc.swap(false, Ordering::AcqRel) {
                                            gpu_h264.request_keyframe();
                                        }
                                        let (src_rect, dest_rect) = compute_vpe_rects(
                                            src_sz,
                                            [config.width, config.height],
                                            &scene.primary_transform,
                                        );
                                        gpu_h264
                                            .encode_dxgi_desktop_surface(
                                                src_rect,
                                                dest_rect,
                                                &scene.overlays,
                                                pts_us,
                                                frame_dur_us,
                                            )
                                            .ok()
                                            .map(|pkts| (pts_us, pkts))
                                    }
                                    Ok(None) => None,
                                    Err(err) => {
                                        dxgi_consecutive_errs =
                                            dxgi_consecutive_errs.saturating_add(1);
                                        if err.to_string().contains("unsupported")
                                            || dxgi_consecutive_errs >= 25
                                        {
                                            dxgi_dup_disabled = true;
                                        }
                                        None
                                    }
                                }
                            }
                        } else if scene.privacy_shield_enabled
                            && !is_foreground_window_in_allowlist(&scene.privacy_shield_allowed)
                        {
                            let now = Instant::now();
                            if next_frame_deadline > now {
                                sleep_accurate(next_frame_deadline - now);
                            }
                            let now2 = Instant::now();
                            next_frame_deadline = if now2 > next_frame_deadline + frame_interval * 2 {
                                now2 + frame_interval
                            } else {
                                next_frame_deadline + frame_interval
                            };
                            let raw_pts = clock.now_pts_us();
                            let pts_us = if last_video_pts_us == 0 {
                                raw_pts
                            } else {
                                raw_pts.max(last_video_pts_us.saturating_add(1000))
                            };
                            last_video_pts_us = pts_us;
                            last_encode_at = now2;
                            if kf_enc.swap(false, Ordering::AcqRel) {
                                gpu_h264.request_keyframe();
                            }
                            gpu_h264
                                .encode_privacy_shield(&scene.overlays, pts_us, frame_dur_us)
                                .ok()
                                .map(|pkts| (pts_us, pkts))
                        } else {
                            // WGC DXGI shared VRAM frame path (for WindowCapture or Optimus fallback)
                            let frame_to_encode: Option<(GpuSharedFrame, u64)> =
                                if let Some(consumer) = &active_consumer {
                                    if let Some(fresh) =
                                        consumer.wait_next_gpu_frame(last_seq, wait_slice)
                                    {
                                        last_seq = fresh.seq;
                                        last_shared = Some(fresh);
                                        let raw_pts = clock.pts_us_for(fresh.captured_at);
                                        Some((fresh, raw_pts))
                                    } else if let Some(prev) = last_shared
                                        && last_encode_at.elapsed() >= frame_interval
                                    {
                                        Some((prev, clock.now_pts_us()))
                                    } else {
                                        None
                                    }
                                } else {
                                    thread::sleep(Duration::from_millis(12));
                                    None
                                };

                            if let Some((shared, raw_pts)) = frame_to_encode {
                                let pts_us = if last_video_pts_us == 0 {
                                    raw_pts
                                } else {
                                    raw_pts.max(last_video_pts_us.saturating_add(1000))
                                };
                                last_video_pts_us = pts_us;
                                last_encode_at = Instant::now();
                                if kf_enc.swap(false, Ordering::AcqRel) {
                                    gpu_h264.request_keyframe();
                                }
                                let (src_rect, dest_rect) = compute_vpe_rects(
                                    [shared.width, shared.height],
                                    [config.width, config.height],
                                    &scene.primary_transform,
                                );
                                gpu_h264
                                    .encode_shared_handle(
                                        shared.shared_handle,
                                        src_rect,
                                        dest_rect,
                                        &scene.overlays,
                                        pts_us,
                                        frame_dur_us,
                                    )
                                    .ok()
                                    .map(|pkts| (pts_us, pkts))
                            } else {
                                None
                            }
                        };

                    if let Some((pts_us, encoded_pkts)) = encoded_video_batch {
                        let origin = *base_pts_us.get_or_insert(pts_us);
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

                    // 5. Service compressed delay FIFO on every loop tick
                    if delay_fifo.is_enabled() {
                        let now = Instant::now();
                        let rem_ms = delay_fifo.remaining_ms(now);
                        delay_rem_enc.store(rem_ms, Ordering::Relaxed);
                        delay_buf_enc.store(delay_fifo.buffered_ms(now), Ordering::Relaxed);
                        delay_ram_enc.store(delay_fifo.total_bytes() as u64, Ordering::Relaxed);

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

                if let Some(old) = active_consumer.take() {
                    old.unregister_gpu_direct_consumer();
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
                    "GPU-Direct encoder exited during startup".to_owned(),
                ));
            }
        };

        Ok(Self {
            started_at: Instant::now(),
            encoder_name,
            delay_secs,
            gpu_direct: true,
            video_tx: None,
            recycle_rx,
            recycle_tx,
            gpu_scene: Some(gpu_scene),
            gpu_scene_version,
            gpu_overlay_tx: Some(gpu_overlay_tx),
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

    /// Returns `true` if this stream runs on the zero-copy D3D11 GPU-Direct pipeline
    /// (decoupled from `wgpu` UI compositing & readbacks).
    pub fn is_gpu_direct(&self) -> bool {
        self.gpu_direct
    }

    /// Updates the live primary capture source, framing transform, and overlay placements
    /// for a GPU-Direct session without blocking or interrupting the stream.
    pub fn update_gpu_scene(&self, scene: GpuDirectSceneState) {
        if let Some(slot) = &self.gpu_scene
            && let Ok(mut guard) = slot.lock()
        {
            *guard = scene;
            self.gpu_scene_version.fetch_add(1, Ordering::Release);
        }
    }

    /// Uploads or replaces a cached overlay texture in the GPU-Direct encoder's VRAM.
    pub fn upsert_gpu_overlay(&self, upload: GpuOverlayUpload) {
        if let Some(tx) = &self.gpu_overlay_tx {
            let _ = tx.try_send(GpuOverlayCommand::Upsert(upload));
        }
    }

    /// Removes a deleted overlay texture from the GPU-Direct encoder's VRAM.
    pub fn remove_gpu_overlay(&self, layer_id: u64) {
        if let Some(tx) = &self.gpu_overlay_tx {
            let _ = tx.try_send(GpuOverlayCommand::Remove(layer_id));
        }
    }

    /// Uploads a custom Privacy Shield image (1 frame) or animated GIF (N frames) into VRAM,
    /// or resets to the built-in obsidian shield when `frames` is empty.
    pub fn set_gpu_privacy_media(&self, frames: Vec<GpuPrivacyFrame>) {
        if let Some(tx) = &self.gpu_overlay_tx {
            let _ = tx.try_send(GpuOverlayCommand::SetPrivacyMedia(frames));
        }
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
        self.gpu_overlay_tx.take();
        if let Some(slot) = &self.gpu_scene
            && let Ok(mut guard) = slot.lock()
            && let Some(c) = guard.primary_capture.take()
        {
            // Wake condvar immediately so GPU-Direct thread exits without waiting for timeout
            c.wake_gpu_waiters();
        }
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

    if ep.port == 0 && ep.host == "private-test" {
        run_private_test_sink_loop(&rx, &stop_flag, &shared);
        return;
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

/// Private Test Stream sink: drains 100% real hardware-encoded H.264 + AAC FLV packets and
/// computes exact live bitrate & frame telemetry without opening any external socket or creating VODs.
fn run_private_test_sink_loop(
    rx: &Receiver<FanoutPacket>,
    stop_flag: &Arc<AtomicBool>,
    shared: &Arc<TargetSharedState>,
) {
    shared.set_state(TargetState::Live);
    let mut window_bytes: u64 = 0;
    let mut window_start = Instant::now();

    while !stop_flag.load(Ordering::Acquire) {
        match rx.recv_timeout(Duration::from_millis(80)) {
            Ok(pkt) => {
                let len = match &pkt {
                    FanoutPacket::VideoSeqHeader(b) | FanoutPacket::AudioSeqHeader(b) => {
                        b.len() as u64
                    }
                    FanoutPacket::Video { flv_data, .. } => {
                        shared.video_frames_sent.fetch_add(1, Ordering::Relaxed);
                        flv_data.len() as u64
                    }
                    FanoutPacket::Audio { flv_data, .. } => flv_data.len() as u64,
                };
                shared.bytes_sent.fetch_add(len, Ordering::Relaxed);
                window_bytes += len;
                let elapsed = window_start.elapsed().as_secs_f64();
                if elapsed >= 0.5 {
                    let kbps = (window_bytes as f64 * 8.0) / (elapsed * 1000.0);
                    shared
                        .bitrate_kbps_bits
                        .store(kbps.to_bits(), Ordering::Relaxed);
                    window_bytes = 0;
                    window_start = Instant::now();
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    shared
        .bitrate_kbps_bits
        .store(0.0f64.to_bits(), Ordering::Relaxed);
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

        let test_ep = parse_rtmp_url(PRIVATE_TEST_INGEST_URL, "").unwrap();
        assert_eq!(test_ep.host, "private-test");
        assert_eq!(test_ep.port, 0);
        assert_eq!(test_ep.tc_url, PRIVATE_TEST_INGEST_URL);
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

    #[test]
    fn compute_vpe_rects_handles_stretch_cover_and_contain_accurately() {
        // 1) Valorant 1440x1080 4:3 stretched -> 1920x1080 16:9 full output
        let mut tf = LayerTransform::fullscreen();
        tf.fit_mode = LayerFitMode::Stretch;
        let (src, dst) = compute_vpe_rects([1440, 1080], [1920, 1080], &tf);
        assert_eq!((src.left, src.top, src.right, src.bottom), (0, 0, 1440, 1080));
        assert_eq!((dst.left, dst.top, dst.right, dst.bottom), (0, 0, 1920, 1080));

        // 2) 1920x1080 16:9 -> 1080x1920 9:16 TikTok Cover (center horizontal crop, zero squish)
        tf.fit_mode = LayerFitMode::Cover;
        let (src, dst) = compute_vpe_rects([1920, 1080], [1080, 1920], &tf);
        assert_eq!(src.top, 0);
        assert_eq!(src.bottom, 1080);
        assert_eq!(src.right - src.left, 608); // 1080 * 9/16 = 607.5 -> 608 px centered crop
        assert_eq!((dst.left, dst.top, dst.right, dst.bottom), (0, 0, 1080, 1920));

        // 3) 1440x1080 4:3 -> 1920x1080 16:9 Contain (pillarboxed 1440px wide centered)
        tf.fit_mode = LayerFitMode::Contain;
        let (src, dst) = compute_vpe_rects([1440, 1080], [1920, 1080], &tf);
        assert_eq!((src.left, src.top, src.right, src.bottom), (0, 0, 1440, 1080));
        assert_eq!((dst.left, dst.top, dst.right, dst.bottom), (240, 0, 1680, 1080));
    }

    #[test]
    fn live_wgc_dxgi_shared_to_gpu_direct_nvenc_zero_cpu_copy_pipeline() {
        use rustcast_capture::{CaptureSession, list_monitors};
        use rustcast_core::LatestFrameMailbox;

        let monitors = match list_monitors() {
            Ok(m) if !m.is_empty() => m,
            _ => return, // Skip cleanly on headless CI without displays
        };
        let mut gpu_enc = match GpuDirectH264Encoder::create(Mp4EncoderConfig::high_quality(
            1920, 1080, 60,
        )) {
            Ok(e) => e,
            Err(_) => return, // Skip cleanly on headless CI without hardware MFT
        };

        let (producer, consumer) = LatestFrameMailbox::new();
        // Simulate tabbed into Valorant: preview_paused=true (0 CPU staging copies!),
        // GPU-Direct consumer registered (DXGI shared VRAM texture ONLY!)
        consumer.set_preview_paused(true);
        consumer.set_min_interval_ms(15);
        consumer.register_gpu_direct_consumer();

        let cap = CaptureSession::start_monitor(0, producer)
            .expect("live monitor 0 capture should start");

        // Wait up to 2s for first live WGC DXGI shared VRAM handle from Windows DWM
        let mut last_seq = 0u64;
        let mut first_shared = None;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Some(f) = consumer.wait_next_gpu_frame(last_seq, Duration::from_millis(100)) {
                last_seq = f.seq;
                first_shared = Some(f);
                break;
            }
        }

        let shared = first_shared.expect("WGC must publish a live DXGI shared VRAM handle");
        assert_ne!(shared.shared_handle, 0);
        assert!(shared.width >= 640 && shared.height >= 360);

        // Encode 60 frames straight from live WGC DXGI shared VRAM texture (0.0 MB/s PCIe!)
        let tf = LayerTransform::fullscreen();
        let (src_rect, dst_rect) =
            compute_vpe_rects([shared.width, shared.height], [1920, 1080], &tf);
        let t0 = Instant::now();
        let mut total_pkts = 0usize;
        let mut keyframes = 0usize;
        let mut sps_pps_found = 0usize;
        let mut current = shared;

        for idx in 0..60u64 {
            if let Some(newer) = consumer.latest_gpu_frame()
                && newer.seq > last_seq
            {
                last_seq = newer.seq;
                current = newer;
            }
            let pkts = gpu_enc
                .encode_shared_handle(
                    current.shared_handle,
                    src_rect,
                    dst_rect,
                    &[],
                    idx * 16_667,
                    16_667,
                )
                .expect("GPU-Direct encode of live WGC DXGI shared handle failed");
            for p in pkts {
                total_pkts += 1;
                if p.is_keyframe {
                    keyframes += 1;
                }
                if extract_sps_pps(&p.annex_b).is_some() {
                    sps_pps_found += 1;
                }
            }
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

        // PROOF OF ZERO PCIe PIXEL READBACK: WGC must NOT have copied ANY frame to CPU RAM!
        assert!(
            consumer.take_latest().is_none(),
            "Zero-Copy Gaming Mode violated: CPU staging frame was published while preview_paused=true!"
        );

        consumer.unregister_gpu_direct_consumer();
        cap.stop();

        eprintln!(
            "LIVE E2E WGC ({}x{}, monitor {}) -> DXGI Shared VRAM -> VPE -> {}: 60 frames in {:.1} ms ({:.2} ms/frame = {:.0} FPS) | pkts={} kf={} sps_pps={} | CPU staging copies=0",
            current.width,
            current.height,
            monitors[0].name,
            gpu_enc.encoder_name(),
            elapsed_ms,
            elapsed_ms / 60.0,
            60_000.0 / elapsed_ms.max(0.1),
            total_pkts,
            keyframes,
            sps_pps_found,
        );
        assert!(total_pkts >= 45, "expected live encoded H.264 packets, got {total_pkts}");
        assert!(keyframes >= 1, "expected at least 1 IDR keyframe");
        assert!(sps_pps_found >= 1, "expected valid SPS/PPS headers");
    }
}
