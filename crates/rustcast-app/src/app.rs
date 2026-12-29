//! Main RustCast hybrid desktop UI:
//! - Multi-layer wgpu WGSL GPU scene compositor (16:9 + 9:16 vertical)
//! - Display Capture + individual Game/Window Capture + Image Overlays
//! - Interactive canvas layer selection, drag-to-move, scale & corner radius controls
//! - Live Windows WASAPI multi-track audio mixer (multiple outputs + multiple mics)
//! - Gaming Mode (0% UI GPU preview pause) + Collapsible Creator/Chat rail

use crate::chat_overlay::ChatOverlayHud;
use crate::config::{
    BroadcastInfo, ChatHudConfig, SavedAudioTrack, SavedStreamTarget, StudioConfig,
    default_recordings_dir,
};
use crate::connect;
use crate::history::{StudioSnapshot, UndoHistory};
use crate::hotkeys::{
    GlobalHotkeyListener, HOTKEY_BINDINGS, HotkeyAction, current_process_ram_mb,
    is_current_process_foreground, set_current_thread_below_normal,
};
use crate::icons::{self, IconKind};
use crate::motion::{Spring1D, SpringConfig, os_prefers_reduced_motion};
use crate::widgets::{self, StudioButtonStyle};
use crate::{layout, theme};
use eframe::egui::{
    self, Color32, ColorImage, CornerRadius, Pos2, Rect, RichText, Stroke, StrokeKind,
    TextureHandle, TextureId, TextureOptions,
};
use eframe::egui_wgpu::{RenderState, wgpu};
use rustcast_audio::{
    AudioDeviceInfo, AudioDeviceKind, AudioMixer, linear_to_meter_level, list_devices,
    smooth_meter,
};
use rustcast_capture::{
    CaptureSession, ThumbnailImage, WindowTarget, capture_monitor_thumbnail,
    capture_window_thumbnail, list_monitors, list_windows,
};
use rustcast_chat::{
    ActivityKind, ChatBadge, ChatEvent, ChatPlatform, DEFAULT_TIKFINITY_WS_URL,
    PlatformConnectionState, TwitchBroadcastUpdate, TwitchSyncResult, UnifiedActivityEvent,
    UnifiedChatManager, UnifiedChatMessage, resolve_twitch_login_from_token,
    sync_twitch_broadcast_info,
};
use rustcast_compositor::{GpuCompositor, Nv12CanvasReadback};
use rustcast_core::{
    CanvasPreset, CanvasTarget, CaptureSource, FrameConsumer, LandscapeResolution,
    LatestFrameMailbox, Layer, LayerFitMode, LayerKind, LayerTransform, MasterClock,
    PipelineMetrics, Scene, VerticalResolution,
};
use rustcast_encode::{
    GpuOverlaySpec, GpuOverlayUpload, GpuVideoRect, Mp4EncoderConfig, detect_hardware_h264_encoder,
};
use rustcast_extensions::{
    WebOverlayFrame, WebOverlayWorker, launch_live_overlay_window, validate_overlay_url,
};
use rustcast_output::{
    GpuDirectSceneState, MultiStreamSession, PRIVATE_TEST_INGEST_URL, RecordingSession,
    StreamPlatform, StreamTarget, TargetState, make_timestamped_mp4_path,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ThumbKey {
    Monitor(usize),
    Window(isize),
}

struct ActiveCapture {
    session: CaptureSession,
    consumer: FrameConsumer,
}

struct AudioTrackUi {
    id: u64,
    label: String,
    kind: AudioDeviceKind,
    selected_device_id: Option<String>,
    volume: f32,
    muted: bool,
    noise_gate: bool,
    smoothed_meter: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    MultiStream,
    LiveChat,
    HotkeysStorage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FastConnectTab {
    QuickChat,
    StreamKeys,
}

impl FastConnectTab {
    const fn index(self) -> usize {
        match self {
            Self::QuickChat => 0,
            Self::StreamKeys => 1,
        }
    }

    const fn from_index(idx: usize) -> Self {
        if idx == 1 {
            Self::StreamKeys
        } else {
            Self::QuickChat
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AddSourceTab {
    Capture,
    WebOverlay,
    Image,
}

impl AddSourceTab {
    const fn index(self) -> usize {
        match self {
            Self::Capture => 0,
            Self::WebOverlay => 1,
            Self::Image => 2,
        }
    }

    const fn from_index(idx: usize) -> Self {
        match idx {
            1 => Self::WebOverlay,
            2 => Self::Image,
            _ => Self::Capture,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewportMode {
    Dual,
    LandscapeOnly,
    VerticalOnly,
}

/// Interactive drag/reshape handle mode for free-roam canvas source editing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CanvasDragMode {
    None,
    Move,
    TopLeft,
    Top,
    TopRight,
    Right,
    BottomRight,
    Bottom,
    BottomLeft,
    Left,
}

fn canvas_preset_aspect(preset: CanvasPreset) -> f32 {
    let dim = preset.dimensions();
    dim[0] as f32 / dim[1] as f32
}

fn stream_platform_color(platform: StreamPlatform) -> Color32 {
    match platform {
        StreamPlatform::Twitch => theme::TWITCH,
        StreamPlatform::TikTok => theme::TIKTOK,
        StreamPlatform::YouTube => theme::YOUTUBE,
        StreamPlatform::Kick => theme::KICK,
        StreamPlatform::Custom => theme::ACCENT,
    }
}

pub struct RustCastApp {
    monitors: Vec<CaptureSource>,
    windows: Vec<WindowTarget>,
    selected_monitor: usize,

    // Dual-Canvas GPU Scene Compositor (16:9 Twitch + 9:16 TikTok sharing 1 VRAM upload)
    wgpu_state: Option<RenderState>,
    compositor: Option<GpuCompositor>,
    compositor_tex_landscape: Option<TextureId>,
    compositor_tex_vertical: Option<TextureId>,
    landscape_readback: Option<Nv12CanvasReadback>,
    vertical_readback: Option<Nv12CanvasReadback>,
    readback_scratch_landscape: Vec<u8>,
    readback_scratch_vertical: Vec<u8>,
    last_landscape_readback: Instant,
    last_vertical_readback: Instant,
    landscape_res: LandscapeResolution,
    vertical_res: VerticalResolution,
    output_fps: u32,
    viewport_mode: ViewportMode,
    active_canvas: CanvasTarget,
    canvas_dirty: bool,

    // Hardware Recording, Save Last 30s Clip & Dual-Canvas Multi-Stream RTMP/RTMPS
    master_clock: MasterClock,
    hw_encoder_name: String,
    recordings_dir: PathBuf,
    recording_session: Option<RecordingSession>,
    recording_audio_sink_id: Option<u64>,
    replay_session: Option<RecordingSession>,
    replay_audio_sink_id: Option<u64>,
    replay_temp_path: Option<PathBuf>,
    stream_targets: Vec<StreamTarget>,
    stream_bitrate_kbps: u32,
    stream_delay_secs: u32,
    stream_session_landscape: Option<MultiStreamSession>,
    stream_audio_sink_landscape: Option<u64>,
    stream_session_vertical: Option<MultiStreamSession>,
    stream_audio_sink_vertical: Option<u64>,
    test_stream_active: bool,
    last_stream_target_states: HashMap<u64, TargetState>,
    last_stream_health_check: Instant,
    show_stream_keys: bool,
    next_target_id: u64,

    // Settings Modal, Persistence, Global In-Game Hotkeys & Live RAM Telemetry
    show_settings_modal: bool,
    settings_tab: SettingsTab,
    hotkeys: GlobalHotkeyListener,
    auto_connect_chat: bool,
    ram_mb: f32,
    last_ram_tick: Instant,

    // Per-layer live WGC capture sessions
    capturing_enabled: bool,
    active_captures: HashMap<u64, ActiveCapture>,
    metrics: PipelineMetrics,
    capture_error: Option<String>,

    // Performance & UI toggles
    gaming_mode: bool,
    auto_gaming_mode: bool,
    app_is_foreground: bool,
    last_fg_check: Instant,
    /// Shared flag telling the pure-Win32 watcher thread that UI repaints are sleeping at 0.00 Hz.
    bg_zero_hz_sleep: Arc<AtomicBool>,
    bg_watcher_stop: Arc<AtomicBool>,
    bg_watcher_handle: Option<thread::JoinHandle<()>>,
    show_creator_rail: bool,

    // OBS-style Scenes & Layers
    scenes: Vec<Scene>,
    active_scene: usize,
    selected_layer_id: Option<u64>,
    undo_history: UndoHistory,
    dragging_layer: bool,
    canvas_drag_mode: CanvasDragMode,
    canvas_drag_aspect: f32,
    canvas_drag_start_transform: Option<LayerTransform>,
    next_id: u64,

    // Add Source modal/popup state + async visual preview thumbnails + Web Extension URL importer
    show_add_source_modal: bool,
    add_source_tab: AddSourceTab,
    add_source_search: String,
    add_source_focus_idx: usize,
    add_source_just_opened: bool,
    add_source_return_focus: bool,
    add_source_submitted: bool,
    image_path_draft: String,
    image_picker_rx: Option<Receiver<(Option<String>, bool)>>,
    ext_name_draft: String,
    ext_url_draft: String,
    ext_width_draft: u32,
    ext_height_draft: u32,
    ext_refresh_draft: u32,
    source_thumbs: HashMap<ThumbKey, TextureHandle>,
    thumb_rx: Option<Receiver<(ThumbKey, ThumbnailImage)>>,
    web_overlay_workers: HashMap<u64, WebOverlayWorker>,
    web_overlay_tx: Sender<WebOverlayFrame>,
    web_overlay_rx: Receiver<WebOverlayFrame>,
    /// Shared flag that pauses periodic headless Chromium refreshes while tabbed into a game.
    web_overlay_game_paused: Arc<AtomicBool>,
    /// Cached decoded RGBA pixels for ImageOverlay & WebOverlay layers (uploaded once to GPU-Direct VRAM).
    overlay_pixel_cache: HashMap<u64, GpuOverlayUpload>,

    // Motion & Reduced Motion accessibility state (21ar/open-ui Edits 1125356806 + 1902100962 + Linear 1379141033)
    reduced_motion: bool,
    viewport_mode_spring: Spring1D,
    canvas_aspect_spring: Spring1D,
    add_source_open_spring: Spring1D,
    add_source_tab_spring: Spring1D,
    show_output_popover: bool,
    output_popover_anchor: Pos2,
    output_popover_spring: Spring1D,
    output_vres_spring: Spring1D,
    output_fps_spring: Spring1D,
    custom_res_w_draft: String,
    custom_res_h_draft: String,
    show_framing_popover: bool,
    framing_popover_anchor: Pos2,
    framing_popover_spring: Spring1D,
    framing_fit_spring: Spring1D,
    show_fast_connect_popover: bool,
    fast_connect_tab: FastConnectTab,
    fast_connect_anchor: Pos2,
    fast_connect_spring: Spring1D,
    fast_connect_tab_spring: Spring1D,
    fast_connect_just_opened: bool,
    broadcast_info: BroadcastInfo,
    show_go_live_modal: bool,
    go_live_spring: Spring1D,
    go_live_just_opened: bool,
    go_live_mode_spring: Spring1D,
    twitch_sync_rx: Option<Receiver<Result<TwitchSyncResult, String>>>,
    twitch_sync_status: Option<String>,
    twitch_login_rx: Option<Receiver<Result<String, String>>>,
    chat_hud_cfg: ChatHudConfig,
    chat_hud: ChatOverlayHud,
    show_hud_popover: bool,
    hud_popover_anchor: Pos2,
    hud_popover_spring: Spring1D,
    privacy_shield_enabled: bool,
    privacy_shield_game: String,
    show_privacy_popover: bool,
    privacy_popover_anchor: Pos2,
    locked_reject_spring: Spring1D,
    toast_spring: Spring1D,

    // Shared A/V Master Clock & Live Real-Time WASAPI Audio Mixer
    audio_mixer: Option<AudioMixer>,
    master_meter: f32,
    output_devices: Vec<AudioDeviceInfo>,
    input_devices: Vec<AudioDeviceInfo>,
    audio_tracks: Vec<AudioTrackUi>,
    next_track_id: u64,
    last_meter_tick: Instant,
    status_toast: Option<(String, Instant)>,

    // Creator rail (Unified Twitch + TikTok + YouTube + Kick Activity Feed & Live Chat)
    chat_manager: UnifiedChatManager,
    chat_filter: Option<ChatPlatform>,
    twitch_channel_draft: String,
    twitch_username_draft: String,
    twitch_oauth_draft: String,
    tiktok_bridge_draft: String,
    youtube_channel_draft: String,
    kick_channel_draft: String,
    show_tikfinity_confirm_modal: bool,
    activities: Vec<UnifiedActivityEvent>,
    chat_messages: Vec<UnifiedChatMessage>,
    chat_draft: String,
    alert_until: Option<Instant>,
}

impl RustCastApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::apply_studio_theme(&cc.egui_ctx);

        let (monitors, capture_error) = match list_monitors() {
            Ok(list) => (list, None),
            Err(err) => (Vec::new(), Some(err.to_string())),
        };
        let windows = list_windows().unwrap_or_default();

        let output_devices = list_devices(AudioDeviceKind::OutputLoopback).unwrap_or_default();
        let input_devices = list_devices(AudioDeviceKind::InputMic).unwrap_or_default();

        let master_clock = MasterClock::new();
        let hw_encoder_name = detect_hardware_h264_encoder();
        let recordings_dir = default_recordings_dir();
        let _ = std::fs::create_dir_all(&recordings_dir);
        let audio_mixer = AudioMixer::start(master_clock).ok();

        let saved_cfg = StudioConfig::load_from(&StudioConfig::default_path());

        let audio_tracks: Vec<AudioTrackUi> = if let Some(cfg) = &saved_cfg
            && !cfg.audio_tracks.is_empty()
        {
            cfg.audio_tracks
                .iter()
                .map(|t| AudioTrackUi {
                    id: t.id,
                    label: t.label.clone(),
                    kind: t.kind(),
                    selected_device_id: t.selected_device_id.clone(),
                    volume: t.volume,
                    muted: t.muted,
                    noise_gate: t.noise_gate,
                    smoothed_meter: 0.0,
                })
                .collect()
        } else {
            vec![
                AudioTrackUi {
                    id: 1,
                    label: "Desktop Audio".to_owned(),
                    kind: AudioDeviceKind::OutputLoopback,
                    selected_device_id: None,
                    volume: 0.85,
                    muted: false,
                    noise_gate: false,
                    smoothed_meter: 0.0,
                },
                AudioTrackUi {
                    id: 2,
                    label: "Microphone".to_owned(),
                    kind: AudioDeviceKind::InputMic,
                    selected_device_id: None,
                    volume: 0.90,
                    muted: false,
                    noise_gate: true,
                    smoothed_meter: 0.0,
                },
            ]
        };

        let next_track_id = audio_tracks.iter().map(|t| t.id).max().unwrap_or(2) + 1;

        if let Some(mixer) = &audio_mixer {
            for t in &audio_tracks {
                mixer.add_track(
                    t.id,
                    t.kind,
                    t.selected_device_id.clone(),
                    t.volume,
                    t.noise_gate,
                );
                if t.muted {
                    mixer.set_track_muted(t.id, true);
                }
            }
        }

        let landscape_res = saved_cfg
            .as_ref()
            .map(|c| c.landscape_res)
            .unwrap_or(LandscapeResolution::P1080);
        let vertical_res = saved_cfg
            .as_ref()
            .map(|c| c.vertical_res)
            .unwrap_or(VerticalResolution::P1080);
        let output_fps = saved_cfg
            .as_ref()
            .map(|c| if c.output_fps == 30 { 30 } else { 60 })
            .unwrap_or(60);
        let dual_canvas_view = saved_cfg
            .as_ref()
            .map(|c| c.dual_canvas_view)
            .unwrap_or(false);
        let saved_preset = saved_cfg
            .as_ref()
            .map(|c| c.canvas_preset)
            .unwrap_or(CanvasPreset::Landscape16x9);
        let viewport_mode = if dual_canvas_view {
            ViewportMode::Dual
        } else if saved_preset == CanvasPreset::Vertical9x16 {
            ViewportMode::VerticalOnly
        } else {
            ViewportMode::LandscapeOnly
        };
        let active_canvas = if viewport_mode == ViewportMode::VerticalOnly {
            CanvasTarget::Vertical
        } else {
            CanvasTarget::Landscape
        };

        let wgpu_state = cc.wgpu_render_state.clone();
        let (
            compositor,
            compositor_tex_landscape,
            compositor_tex_vertical,
            landscape_readback,
            vertical_readback,
        ) = if let Some(state) = &wgpu_state {
            let l_dim = landscape_res.dimensions();
            let v_dim = vertical_res.dimensions();
            let comp = GpuCompositor::new_dual(&state.device, &state.queue, l_dim, v_dim);
            let tex_l = state.renderer.write().register_native_texture(
                &state.device,
                comp.output_view_for(CanvasTarget::Landscape),
                wgpu::FilterMode::Linear,
            );
            let tex_v = state.renderer.write().register_native_texture(
                &state.device,
                comp.output_view_for(CanvasTarget::Vertical),
                wgpu::FilterMode::Linear,
            );
            let rb_l = Nv12CanvasReadback::new(
                &state.device,
                &state.queue,
                comp.output_view_for(CanvasTarget::Landscape),
                l_dim,
            );
            let rb_v = Nv12CanvasReadback::new(
                &state.device,
                &state.queue,
                comp.output_view_for(CanvasTarget::Vertical),
                v_dim,
            );
            (Some(comp), Some(tex_l), Some(tex_v), Some(rb_l), Some(rb_v))
        } else {
            (None, None, None, None, None)
        };

        let default_scenes = vec![
            Scene {
                id: 1,
                name: "Main Gameplay".to_owned(),
                layers: vec![Layer {
                    id: 10,
                    name: "Primary Display".to_owned(),
                    kind: LayerKind::DisplayCapture { monitor_index: 0 },
                    transform: LayerTransform::fullscreen_stretch(),
                    vertical_transform: None,
                    visible: true,
                    visible_vertical: true,
                    locked: false,
                }],
            },
            Scene {
                id: 2,
                name: "Just Chatting".to_owned(),
                layers: vec![
                    Layer {
                        id: 20,
                        name: "Studio Backdrop".to_owned(),
                        kind: LayerKind::SolidColor {
                            rgba: [0.06, 0.08, 0.12, 1.0],
                        },
                        transform: LayerTransform::fullscreen(),
                        vertical_transform: None,
                        visible: true,
                        visible_vertical: true,
                        locked: true,
                    },
                    Layer {
                        id: 21,
                        name: "Display PiP".to_owned(),
                        kind: LayerKind::DisplayCapture { monitor_index: 0 },
                        transform: LayerTransform::from_box(0.06, 0.10, 0.62, 0.62, 1.0, 0.03),
                        vertical_transform: None,
                        visible: true,
                        visible_vertical: true,
                        locked: false,
                    },
                ],
            },
            Scene {
                id: 3,
                name: "Starting Soon".to_owned(),
                layers: vec![Layer {
                    id: 30,
                    name: "Midnight Backdrop".to_owned(),
                    kind: LayerKind::SolidColor {
                        rgba: [0.05, 0.07, 0.11, 1.0],
                    },
                    transform: LayerTransform::fullscreen(),
                    vertical_transform: None,
                    visible: true,
                    visible_vertical: true,
                    locked: true,
                }],
            },
            Scene {
                id: 4,
                name: "Be Right Back".to_owned(),
                layers: vec![Layer {
                    id: 40,
                    name: "Carbon Backdrop".to_owned(),
                    kind: LayerKind::SolidColor {
                        rgba: [0.08, 0.07, 0.09, 1.0],
                    },
                    transform: LayerTransform::fullscreen(),
                    vertical_transform: None,
                    visible: true,
                    visible_vertical: true,
                    locked: true,
                }],
            },
        ];

        let scenes = match &saved_cfg {
            Some(cfg) if !cfg.scenes.is_empty() => cfg.scenes.clone(),
            _ => default_scenes,
        };
        let active_scene = saved_cfg
            .as_ref()
            .map(|c| c.active_scene.min(scenes.len().saturating_sub(1)))
            .unwrap_or(0);
        let selected_layer_id = scenes
            .get(active_scene)
            .and_then(|s| s.layers.last().map(|l| l.id));
        let next_id = scenes
            .iter()
            .flat_map(|s| s.layers.iter().map(|l| l.id).chain(std::iter::once(s.id)))
            .max()
            .unwrap_or(100)
            + 1;

        let default_targets = vec![
            StreamTarget {
                id: 1,
                platform: StreamPlatform::Twitch,
                name: "Twitch".to_owned(),
                ingest_url: StreamPlatform::Twitch.default_ingest_url().to_owned(),
                stream_key: String::new(),
                enabled: true,
                canvas: CanvasTarget::Landscape,
            },
            StreamTarget {
                id: 2,
                platform: StreamPlatform::TikTok,
                name: "TikTok Live".to_owned(),
                ingest_url: StreamPlatform::TikTok.default_ingest_url().to_owned(),
                stream_key: String::new(),
                enabled: false,
                canvas: CanvasTarget::Vertical,
            },
            StreamTarget {
                id: 3,
                platform: StreamPlatform::YouTube,
                name: "YouTube".to_owned(),
                ingest_url: StreamPlatform::YouTube.default_ingest_url().to_owned(),
                stream_key: String::new(),
                enabled: false,
                canvas: CanvasTarget::Landscape,
            },
            StreamTarget {
                id: 4,
                platform: StreamPlatform::Kick,
                name: "Kick".to_owned(),
                ingest_url: StreamPlatform::Kick.default_ingest_url().to_owned(),
                stream_key: String::new(),
                enabled: false,
                canvas: CanvasTarget::Landscape,
            },
        ];
        let stream_targets: Vec<StreamTarget> = match &saved_cfg {
            Some(cfg) if !cfg.stream_targets.is_empty() => cfg
                .stream_targets
                .iter()
                .cloned()
                .map(SavedStreamTarget::into_target)
                .collect(),
            _ => default_targets,
        };
        let next_target_id = stream_targets.iter().map(|t| t.id).max().unwrap_or(9) + 1;
        let stream_bitrate_kbps = saved_cfg
            .as_ref()
            .map(|c| c.stream_bitrate_kbps)
            .unwrap_or(6000);
        let stream_delay_secs = saved_cfg
            .as_ref()
            .map(|c| c.stream_delay_secs.min(300))
            .unwrap_or(0);
        let show_creator_rail = saved_cfg
            .as_ref()
            .map(|c| c.show_creator_rail)
            .unwrap_or(true);
        let hotkeys_enabled = saved_cfg.as_ref().map(|c| c.hotkeys_enabled).unwrap_or(true);
        let auto_gaming_mode = saved_cfg
            .as_ref()
            .map(|c| c.auto_gaming_mode)
            .unwrap_or(true);
        let auto_connect_chat = saved_cfg
            .as_ref()
            .map(|c| c.auto_connect_chat)
            .unwrap_or(true);
        let twitch_channel_draft = saved_cfg
            .as_ref()
            .map(|c| c.twitch_channel.clone())
            .unwrap_or_default();
        let twitch_username_draft = saved_cfg
            .as_ref()
            .map(|c| c.twitch_username.clone())
            .unwrap_or_default();
        let twitch_oauth_draft = saved_cfg
            .as_ref()
            .map(|c| c.twitch_oauth.clone())
            .unwrap_or_default();
        let chat_hud_cfg = saved_cfg
            .as_ref()
            .map(|c| c.chat_hud.clone())
            .unwrap_or_default();
        let chat_hud = ChatOverlayHud::start(chat_hud_cfg.clone());
        let tiktok_bridge_draft = saved_cfg
            .as_ref()
            .map(|c| c.tiktok_ws_relay.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_TIKFINITY_WS_URL.to_owned());
        let youtube_channel_draft = saved_cfg
            .as_ref()
            .map(|c| c.youtube_channel.clone())
            .unwrap_or_default();
        let kick_channel_draft = saved_cfg
            .as_ref()
            .map(|c| c.kick_channel.clone())
            .unwrap_or_default();

        let (web_overlay_tx, web_overlay_rx) = mpsc::channel();

        let mut app = Self {
            monitors,
            windows,
            selected_monitor: 0,
            wgpu_state,
            compositor,
            compositor_tex_landscape,
            compositor_tex_vertical,
            landscape_readback,
            vertical_readback,
            readback_scratch_landscape: Vec::new(),
            readback_scratch_vertical: Vec::new(),
            last_landscape_readback: Instant::now() - Duration::from_secs(1),
            last_vertical_readback: Instant::now() - Duration::from_secs(1),
            landscape_res,
            vertical_res,
            output_fps,
            viewport_mode,
            active_canvas,
            canvas_dirty: true,
            master_clock,
            hw_encoder_name,
            recordings_dir,
            recording_session: None,
            recording_audio_sink_id: None,
            replay_session: None,
            replay_audio_sink_id: None,
            replay_temp_path: None,
            stream_targets,
            stream_bitrate_kbps,
            stream_delay_secs,
            stream_session_landscape: None,
            stream_audio_sink_landscape: None,
            stream_session_vertical: None,
            stream_audio_sink_vertical: None,
            test_stream_active: false,
            last_stream_target_states: HashMap::new(),
            last_stream_health_check: Instant::now() - Duration::from_secs(1),
            show_stream_keys: false,
            next_target_id,
            show_settings_modal: false,
            settings_tab: SettingsTab::MultiStream,
            hotkeys: {
                let wake_ctx = cc.egui_ctx.clone();
                GlobalHotkeyListener::start_with_wake(
                    hotkeys_enabled,
                    Some(Arc::new(move || wake_ctx.request_repaint())),
                )
            },
            auto_connect_chat,
            ram_mb: current_process_ram_mb(),
            last_ram_tick: Instant::now(),
            capturing_enabled: false,
            active_captures: HashMap::new(),
            metrics: PipelineMetrics::new(60),
            capture_error,
            gaming_mode: false,
            auto_gaming_mode,
            app_is_foreground: true,
            last_fg_check: Instant::now(),
            bg_zero_hz_sleep: Arc::new(AtomicBool::new(false)),
            bg_watcher_stop: Arc::new(AtomicBool::new(false)),
            bg_watcher_handle: None,
            show_creator_rail,
            undo_history: UndoHistory::new(StudioSnapshot {
                scenes: scenes.clone(),
                active_scene,
                selected_layer_id,
            }),
            scenes,
            active_scene,
            selected_layer_id,
            dragging_layer: false,
            canvas_drag_mode: CanvasDragMode::None,
            canvas_drag_aspect: 16.0 / 9.0,
            canvas_drag_start_transform: None,
            next_id,
            show_add_source_modal: false,
            add_source_tab: AddSourceTab::Capture,
            add_source_search: String::new(),
            add_source_focus_idx: 0,
            add_source_just_opened: false,
            add_source_return_focus: false,
            add_source_submitted: false,
            image_path_draft: String::new(),
            image_picker_rx: None,
            ext_name_draft: "Valorant Rank Overlay".to_owned(),
            ext_url_draft: String::new(),
            ext_width_draft: 520,
            ext_height_draft: 160,
            ext_refresh_draft: 90,
            source_thumbs: HashMap::new(),
            thumb_rx: None,
            web_overlay_workers: HashMap::new(),
            web_overlay_tx,
            web_overlay_rx,
            web_overlay_game_paused: Arc::new(AtomicBool::new(false)),
            overlay_pixel_cache: HashMap::new(),
            reduced_motion: saved_cfg
                .as_ref()
                .map(|c| c.reduced_motion)
                .unwrap_or_else(os_prefers_reduced_motion),
            viewport_mode_spring: Spring1D::new(
                if viewport_mode == ViewportMode::VerticalOnly {
                    1.0
                } else {
                    0.0
                },
                SpringConfig::snappy(),
            ),
            canvas_aspect_spring: Spring1D::new(
                canvas_preset_aspect(saved_preset),
                SpringConfig::snappy(),
            ),
            add_source_open_spring: Spring1D::new(0.0, SpringConfig::sheet()),
            add_source_tab_spring: Spring1D::new(0.0, SpringConfig::snappy()),
            show_output_popover: false,
            output_popover_anchor: Pos2::new(420.0, 46.0),
            output_popover_spring: Spring1D::new(0.0, SpringConfig::sheet()),
            output_vres_spring: Spring1D::new(
                vertical_res.index() as f32,
                SpringConfig::snappy(),
            ),
            output_fps_spring: Spring1D::new(
                if output_fps == 60 { 1.0 } else { 0.0 },
                SpringConfig::snappy(),
            ),
            custom_res_w_draft: landscape_res.dimensions()[0].to_string(),
            custom_res_h_draft: landscape_res.dimensions()[1].to_string(),
            show_framing_popover: false,
            framing_popover_anchor: Pos2::new(260.0, 90.0),
            framing_popover_spring: Spring1D::new(0.0, SpringConfig::sheet()),
            framing_fit_spring: Spring1D::new(0.0, SpringConfig::snappy()),
            show_fast_connect_popover: false,
            fast_connect_tab: FastConnectTab::QuickChat,
            fast_connect_anchor: Pos2::new(520.0, 46.0),
            fast_connect_spring: Spring1D::new(0.0, SpringConfig::sheet()),
            fast_connect_tab_spring: Spring1D::new(0.0, SpringConfig::snappy()),
            fast_connect_just_opened: false,
            broadcast_info: saved_cfg
                .as_ref()
                .map(|c| c.broadcast.clone())
                .unwrap_or_default(),
            show_go_live_modal: false,
            go_live_spring: Spring1D::new(0.0, SpringConfig::sheet()),
            go_live_just_opened: false,
            go_live_mode_spring: Spring1D::new(
                if saved_cfg
                    .as_ref()
                    .map(|c| c.broadcast.same_for_all)
                    .unwrap_or(true)
                {
                    0.0
                } else {
                    1.0
                },
                SpringConfig::snappy(),
            ),
            twitch_sync_rx: None,
            twitch_sync_status: None,
            twitch_login_rx: None,
            chat_hud_cfg,
            chat_hud,
            show_hud_popover: false,
            hud_popover_anchor: Pos2::new(660.0, 46.0),
            hud_popover_spring: Spring1D::new(0.0, SpringConfig::sheet()),
            privacy_shield_enabled: saved_cfg
                .as_ref()
                .map(|c| c.privacy_shield_enabled)
                .unwrap_or(false),
            privacy_shield_game: saved_cfg
                .as_ref()
                .map(|c| c.privacy_shield_game.clone())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "VALORANT".to_owned()),
            show_privacy_popover: false,
            privacy_popover_anchor: Pos2::new(760.0, 46.0),
            locked_reject_spring: Spring1D::new(0.0, SpringConfig::bounce()),
            toast_spring: Spring1D::new(0.0, SpringConfig::sheet()),
            audio_mixer,
            master_meter: 0.0,
            output_devices,
            input_devices,
            audio_tracks,
            next_track_id,
            last_meter_tick: Instant::now(),
            status_toast: None,
            chat_manager: UnifiedChatManager::new(),
            chat_filter: None,
            twitch_channel_draft,
            twitch_username_draft,
            twitch_oauth_draft,
            tiktok_bridge_draft,
            youtube_channel_draft,
            kick_channel_draft,
            show_tikfinity_confirm_modal: false,
            activities: vec![
                UnifiedActivityEvent {
                    platform: ChatPlatform::System,
                    kind: ActivityKind::System,
                    user: "Engine".to_owned(),
                    action: "Hardware GPU compositor ready".to_owned(),
                    age: "now".to_owned(),
                },
                UnifiedActivityEvent {
                    platform: ChatPlatform::System,
                    kind: ActivityKind::System,
                    user: "Chat".to_owned(),
                    action: "Click Link to connect Twitch, TikTok, YT, or Kick".to_owned(),
                    age: "now".to_owned(),
                },
            ],
            chat_messages: vec![UnifiedChatMessage {
                platform: ChatPlatform::System,
                author: "VantaCast".to_owned(),
                author_rgb: [245, 245, 247],
                badges: Vec::new(),
                body: "Unified Twitch + TikTok + YouTube + Kick live chat ready. Click Link to join any channel, or click + in Sources to import a Valorant Rank Overlay / Browser Source URL.".to_owned(),
            }],
            chat_draft: String::new(),
            alert_until: None,
        };

        // Reload saved ImageOverlay textures & start saved WebOverlay workers
        app.reload_saved_static_layers();
        app.sync_scene_web_overlays();

        // Pure-Win32 0%-GPU foreground watcher: lets VantaCast drop to TRUE 0.00 Hz SwapChain
        // Presents while tabbed into Valorant, and wakes the UI immediately on Alt-Tab back!
        {
            let sleep_flag = Arc::clone(&app.bg_zero_hz_sleep);
            let stop_flag = Arc::clone(&app.bg_watcher_stop);
            let wake_ctx = cc.egui_ctx.clone();
            app.bg_watcher_handle = thread::Builder::new()
                .name("rustcast-bg-wake".to_owned())
                .spawn(move || {
                    set_current_thread_below_normal(true);
                    while !stop_flag.load(Ordering::Acquire) {
                        thread::sleep(Duration::from_millis(160));
                        if sleep_flag.load(Ordering::Acquire) && is_current_process_foreground() {
                            sleep_flag.store(false, Ordering::Release);
                            wake_ctx.request_repaint();
                        }
                    }
                })
                .ok();
        }

        // Auto-connect saved chat channels on startup (including saved Twitch OAuth reply token!)
        if app.auto_connect_chat {
            if !app.twitch_channel_draft.trim().is_empty() {
                let user_opt = (!app.twitch_username_draft.trim().is_empty())
                    .then_some(app.twitch_username_draft.as_str());
                let oauth_opt = (!app.twitch_oauth_draft.trim().is_empty())
                    .then_some(app.twitch_oauth_draft.as_str());
                let _ = app
                    .chat_manager
                    .connect_twitch(&app.twitch_channel_draft, user_opt, oauth_opt);
            } else if !app.twitch_oauth_draft.trim().is_empty() {
                app.trigger_twitch_login_resolve();
            }
            if !app.youtube_channel_draft.trim().is_empty() {
                let _ = app.chat_manager.connect_youtube(&app.youtube_channel_draft);
            }
            if !app.kick_channel_draft.trim().is_empty() {
                let _ = app.chat_manager.connect_kick(&app.kick_channel_draft);
            }
        }

        app
    }

    fn reload_saved_static_layers(&mut self) {
        let mut uploaded_ids = Vec::new();
        if let (Some(state), Some(comp)) = (&self.wgpu_state, &mut self.compositor) {
            for scene in &self.scenes {
                for layer in &scene.layers {
                    if let LayerKind::ImageOverlay { path } = &layer.kind
                        && let Ok((w, h, rgba)) = comp.load_image_layer_rgba(
                            &state.device,
                            &state.queue,
                            layer.id,
                            Path::new(path),
                        )
                    {
                        self.overlay_pixel_cache.insert(
                            layer.id,
                            GpuOverlayUpload {
                                layer_id: layer.id,
                                width: w,
                                height: h,
                                rgba,
                            },
                        );
                        uploaded_ids.push(layer.id);
                    }
                }
            }
        }
        for id in uploaded_ids {
            if let Some(up) = self.overlay_pixel_cache.get(&id) {
                self.push_overlay_to_gpu_streams(up);
            }
        }
    }

    fn apply_undo_snapshot(&mut self, snap: StudioSnapshot) {
        self.dragging_layer = false;
        self.canvas_drag_mode = CanvasDragMode::None;
        self.canvas_drag_start_transform = None;
        self.scenes = snap.scenes;
        self.active_scene = snap
            .active_scene
            .min(self.scenes.len().saturating_sub(1));
        self.selected_layer_id = snap.selected_layer_id;
        self.reload_saved_static_layers();
        self.sync_scene_captures();
        self.canvas_dirty = true;
        let _ = self.save_studio_config();
    }

    fn perform_undo(&mut self) {
        if let Some(snap) =
            self.undo_history
                .undo(&self.scenes, self.active_scene, self.selected_layer_id)
        {
            self.apply_undo_snapshot(snap);
            let left = self.undo_history.undo_len();
            if left > 0 {
                self.toast(format!("Undid change ({left} left)"));
            } else {
                self.toast("Undid last change");
            }
        } else {
            self.toast("Nothing to undo");
        }
    }

    fn perform_redo(&mut self) {
        if let Some(snap) = self.undo_history.redo() {
            self.apply_undo_snapshot(snap);
            self.toast("Redid change");
        } else {
            self.toast("Nothing to redo");
        }
    }

    fn save_studio_config(&self) -> Result<(), String> {
        let legacy_preset = if self.viewport_mode == ViewportMode::VerticalOnly {
            CanvasPreset::Vertical9x16
        } else {
            CanvasPreset::Landscape16x9
        };
        let cfg = StudioConfig {
            canvas_preset: legacy_preset,
            landscape_res: self.landscape_res,
            vertical_res: self.vertical_res,
            output_fps: self.output_fps,
            dual_canvas_view: self.viewport_mode == ViewportMode::Dual,
            show_creator_rail: self.show_creator_rail,
            hotkeys_enabled: self.hotkeys.is_enabled(),
            stream_bitrate_kbps: self.stream_bitrate_kbps,
            stream_delay_secs: self.stream_delay_secs,
            broadcast: self.broadcast_info.clone(),
            scenes: self.scenes.clone(),
            active_scene: self.active_scene,
            audio_tracks: self
                .audio_tracks
                .iter()
                .map(|t| SavedAudioTrack {
                    id: t.id,
                    label: t.label.clone(),
                    is_mic: t.kind == AudioDeviceKind::InputMic,
                    selected_device_id: t.selected_device_id.clone(),
                    volume: t.volume,
                    muted: t.muted,
                    noise_gate: t.noise_gate,
                })
                .collect(),
            stream_targets: self
                .stream_targets
                .iter()
                .map(SavedStreamTarget::from_target)
                .collect(),
            twitch_channel: self.twitch_channel_draft.clone(),
            twitch_username: self.twitch_username_draft.clone(),
            twitch_oauth: self.twitch_oauth_draft.clone(),
            tiktok_ws_relay: self.tiktok_bridge_draft.clone(),
            youtube_channel: self.youtube_channel_draft.clone(),
            kick_channel: self.kick_channel_draft.clone(),
            auto_connect_chat: self.auto_connect_chat,
            reduced_motion: self.reduced_motion,
            auto_gaming_mode: self.auto_gaming_mode,
            chat_hud: self.chat_hud_cfg.clone(),
            privacy_shield_enabled: self.privacy_shield_enabled,
            privacy_shield_game: self.privacy_shield_game.clone(),
        };
        cfg.save_to(&StudioConfig::default_path())
    }

    fn process_global_hotkeys(&mut self) {
        for action in self.hotkeys.drain_actions() {
            match action {
                HotkeyAction::SwitchScene(idx) => {
                    if idx < self.scenes.len() && idx != self.active_scene {
                        self.active_scene = idx;
                        self.selected_layer_id = self
                            .scenes
                            .get(idx)
                            .and_then(|s| s.layers.last().map(|l| l.id));
                        self.sync_scene_captures();
                        if let Some(s) = self.scenes.get(idx) {
                            self.toast(format!("Switched Scene: {}", s.name));
                        }
                    }
                }
                HotkeyAction::ToggleMicMute => {
                    let mut any_muted = false;
                    let mut target_mute = true;
                    if let Some(first_mic) = self
                        .audio_tracks
                        .iter()
                        .find(|t| t.kind == AudioDeviceKind::InputMic)
                    {
                        target_mute = !first_mic.muted;
                    }
                    for track in &mut self.audio_tracks {
                        if track.kind == AudioDeviceKind::InputMic {
                            track.muted = target_mute;
                            any_muted = true;
                            if let Some(mixer) = &self.audio_mixer {
                                mixer.set_track_muted(track.id, target_mute);
                            }
                        }
                    }
                    if any_muted {
                        self.toast(if target_mute {
                            "Microphone Muted (Hotkey)"
                        } else {
                            "Microphone Unmuted (Hotkey)"
                        });
                    }
                }
                HotkeyAction::ToggleRecording => {
                    if self.recording_session.is_some() {
                        self.stop_recording();
                    } else {
                        self.start_recording();
                    }
                }
                HotkeyAction::SaveLast30sClip => {
                    self.save_replay_clip();
                }
                HotkeyAction::ToggleGamingMode => {
                    self.set_gaming_mode(!self.gaming_mode);
                    self.toast(if self.gaming_mode {
                        "Gaming Mode ON (0% UI GPU)"
                    } else {
                        "Gaming Mode OFF"
                    });
                }
            }
        }
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn is_capturing(&self) -> bool {
        self.capturing_enabled
            && self
                .active_captures
                .values()
                .any(|c| c.session.is_running())
    }

    fn total_dropped(&self) -> u64 {
        self.active_captures
            .values()
            .map(|c| c.consumer.dropped_count())
            .sum()
    }

    fn refresh_devices(&mut self) {
        match list_monitors() {
            Ok(list) => {
                self.monitors = list;
                if self.selected_monitor >= self.monitors.len() {
                    self.selected_monitor = 0;
                }
                self.capture_error = None;
            }
            Err(err) => {
                self.capture_error = Some(err.to_string());
            }
        }
        self.windows = list_windows().unwrap_or_default();
        self.output_devices = list_devices(AudioDeviceKind::OutputLoopback).unwrap_or_default();
        self.input_devices = list_devices(AudioDeviceKind::InputMic).unwrap_or_default();
    }

    fn canvas_dimensions(&self, target: CanvasTarget) -> [u32; 2] {
        match target {
            CanvasTarget::Landscape => self.landscape_res.dimensions(),
            CanvasTarget::Vertical => self.vertical_res.dimensions(),
        }
    }

    /// Effective viewport mode: shows Dual (`16:9` + `9:16`) automatically whenever streaming
    /// live to a vertical TikTok target alongside 16:9, or when the user enables Dual Preview.
    fn effective_viewport_mode(&self) -> ViewportMode {
        if self.viewport_mode == ViewportMode::Dual
            || (self.stream_session_landscape.is_some() && self.stream_session_vertical.is_some())
        {
            ViewportMode::Dual
        } else if self.stream_session_vertical.is_some() {
            ViewportMode::VerticalOnly
        } else {
            self.viewport_mode
        }
    }

    fn set_viewport_mode(&mut self, mode: ViewportMode) {
        self.viewport_mode = mode;
        let single_idx = if mode == ViewportMode::VerticalOnly {
            1.0
        } else {
            0.0
        };
        self.viewport_mode_spring
            .set_target(single_idx, self.reduced_motion);
        match mode {
            ViewportMode::LandscapeOnly => {
                self.active_canvas = CanvasTarget::Landscape;
                self.canvas_aspect_spring
                    .set_target(self.landscape_res.aspect(), self.reduced_motion);
            }
            ViewportMode::VerticalOnly => {
                self.active_canvas = CanvasTarget::Vertical;
                self.canvas_aspect_spring
                    .set_target(9.0 / 16.0, self.reduced_motion);
            }
            ViewportMode::Dual => {}
        }
        self.canvas_dirty = true;
    }

    fn set_landscape_resolution(&mut self, res: LandscapeResolution) {
        if self.landscape_res == res {
            return;
        }
        // Only lock during active live stream or MP4 recording; if only Save Last 30s is armed,
        // seamlessly restart the 30s clip buffer at the new resolution!
        if self.is_streaming() || self.recording_session.is_some() {
            self.locked_reject_spring.kick(14.0, self.reduced_motion);
            self.toast("Stop active Stream or Recording before changing resolution");
            return;
        }
        let had_replay = self.replay_session.is_some();
        if had_replay {
            self.stop_replay_buffer_discard();
        }
        self.landscape_res = res;
        let dim = res.dimensions();
        self.custom_res_w_draft = dim[0].to_string();
        self.custom_res_h_draft = dim[1].to_string();
        if self.viewport_mode == ViewportMode::LandscapeOnly {
            self.canvas_aspect_spring
                .set_target(res.aspect(), self.reduced_motion);
        }
        self.canvas_dirty = true;
        if let (Some(state), Some(comp), Some(tex_id)) = (
            &self.wgpu_state,
            &mut self.compositor,
            self.compositor_tex_landscape,
        ) && comp.resize_canvas_for(&state.device, CanvasTarget::Landscape, dim)
        {
            state
                .renderer
                .write()
                .update_egui_texture_from_wgpu_texture(
                    &state.device,
                    comp.output_view_for(CanvasTarget::Landscape),
                    wgpu::FilterMode::Linear,
                    tex_id,
                );
            self.landscape_readback = Some(Nv12CanvasReadback::new(
                &state.device,
                &state.queue,
                comp.output_view_for(CanvasTarget::Landscape),
                dim,
            ));
        }
        if had_replay {
            self.arm_replay_buffer();
        }
        let _ = self.save_studio_config();
        self.toast(format!("Stream output resolution set to {}x{}", dim[0], dim[1]));
    }

    /// Sets `LayerFitMode` (e.g. `Stretch` for 4:3 1440x1080 -> 16:9 1920x1080) on all capture sources
    /// in the active scene so stretched-res games fill the stream cleanly with zero crop and zero black bars.
    fn set_active_scene_capture_fit(&mut self, fit: LayerFitMode) {
        if let Some(scene) = self.scenes.get_mut(self.active_scene) {
            for layer in &mut scene.layers {
                if matches!(
                    layer.kind,
                    LayerKind::DisplayCapture { .. } | LayerKind::WindowCapture { .. }
                ) {
                    layer.transform.fit_mode = fit;
                }
            }
        }
        self.canvas_dirty = true;
        let _ = self.save_studio_config();
    }

    fn active_scene_capture_is_stretched(&self) -> bool {
        self.scenes.get(self.active_scene).is_some_and(|scene| {
            scene.layers.iter().any(|l| {
                matches!(
                    l.kind,
                    LayerKind::DisplayCapture { .. } | LayerKind::WindowCapture { .. }
                ) && l.transform.fit_mode == LayerFitMode::Stretch
            })
        })
    }

    fn set_vertical_resolution(&mut self, res: VerticalResolution) {
        if self.vertical_res == res {
            return;
        }
        if self.is_output_active() {
            self.locked_reject_spring.kick(14.0, self.reduced_motion);
            self.toast("Stop Streaming / Recording / Save Last 30s before changing resolution");
            return;
        }
        self.vertical_res = res;
        self.output_vres_spring
            .set_target(res.index() as f32, self.reduced_motion);
        self.canvas_dirty = true;
        let dim = res.dimensions();
        if let (Some(state), Some(comp), Some(tex_id)) = (
            &self.wgpu_state,
            &mut self.compositor,
            self.compositor_tex_vertical,
        ) && comp.resize_canvas_for(&state.device, CanvasTarget::Vertical, dim)
        {
            state
                .renderer
                .write()
                .update_egui_texture_from_wgpu_texture(
                    &state.device,
                    comp.output_view_for(CanvasTarget::Vertical),
                    wgpu::FilterMode::Linear,
                    tex_id,
                );
            self.vertical_readback = Some(Nv12CanvasReadback::new(
                &state.device,
                &state.queue,
                comp.output_view_for(CanvasTarget::Vertical),
                dim,
            ));
        }
    }

    fn set_output_fps(&mut self, fps: u32) {
        let fps = if fps == 30 { 30 } else { 60 };
        if self.output_fps == fps {
            return;
        }
        if self.is_output_active() {
            self.locked_reject_spring.kick(14.0, self.reduced_motion);
            self.toast("Stop Streaming / Recording / Save Last 30s before changing FPS");
            return;
        }
        self.output_fps = fps;
        let min_ms = if fps <= 30 { 32 } else { 15 };
        for cap in self.active_captures.values() {
            cap.consumer.set_min_interval_ms(min_ms);
        }
        self.output_fps_spring.set_target(
            if fps == 60 { 1.0 } else { 0.0 },
            self.reduced_motion,
        );
    }

    fn is_streaming(&self) -> bool {
        self.stream_session_landscape.is_some() || self.stream_session_vertical.is_some()
    }

    fn is_output_active(&self) -> bool {
        self.recording_session.is_some()
            || self.replay_session.is_some()
            || self.is_streaming()
    }

    /// Returns `true` when any active output still requires `wgpu` compositing + CPU readback
    /// (local MP4 recording, Save Last 30s, or a legacy non-GPU-Direct fallback stream).
    fn needs_wgpu_output(&self) -> bool {
        self.recording_session.is_some()
            || self.replay_session.is_some()
            || self
                .stream_session_landscape
                .as_ref()
                .is_some_and(|s| !s.is_gpu_direct())
            || self
                .stream_session_vertical
                .as_ref()
                .is_some_and(|s| !s.is_gpu_direct())
    }

    /// Builds a hardware VPE scene snapshot (primary DXGI capture + visible overlays)
    /// for Zero-Copy GPU-Direct streaming on `target` (`Landscape` or `Vertical`).
    fn build_gpu_direct_scene_state(&self, target: CanvasTarget) -> GpuDirectSceneState {
        let Some(scene) = self.scenes.get(self.active_scene) else {
            return GpuDirectSceneState::default();
        };
        let [out_w, out_h] = match target {
            CanvasTarget::Landscape => self.landscape_res.dimensions(),
            CanvasTarget::Vertical => self.vertical_res.dimensions(),
        };

        let mut primary_capture: Option<FrameConsumer> = None;
        let mut dxgi_monitor_index: Option<usize> = None;
        let mut primary_transform = if target == CanvasTarget::Landscape {
            LayerTransform::fullscreen_stretch()
        } else {
            LayerTransform::fullscreen()
        };
        let mut overlays: Vec<GpuOverlaySpec> = Vec::new();

        for layer in &scene.layers {
            if !layer.visible_for(target) {
                continue;
            }
            let tf = layer.transform_for(target);
            match &layer.kind {
                LayerKind::DisplayCapture { monitor_index } => {
                    // Use Single-Device DXGI Desktop Duplication directly inside GpuDirectH264Encoder
                    // (0 WGC thread, 0 cross-device Flush!) with WGC fallback if needed.
                    dxgi_monitor_index = Some(*monitor_index);
                    primary_capture = self
                        .active_captures
                        .get(&layer.id)
                        .map(|c| c.consumer.clone());
                    primary_transform = tf;
                }
                LayerKind::WindowCapture { .. } => {
                    if let Some(cap) = self.active_captures.get(&layer.id) {
                        dxgi_monitor_index = None;
                        primary_capture = Some(cap.consumer.clone());
                        primary_transform = tf;
                    }
                }
                LayerKind::ImageOverlay { .. } | LayerKind::WebOverlay { .. } => {
                    let left = ((tf.x * out_w as f32).round() as i32).clamp(0, (out_w as i32 - 2).max(0));
                    let top = ((tf.y * out_h as f32).round() as i32).clamp(0, (out_h as i32 - 2).max(0));
                    let right = (((tf.x + tf.width) * out_w as f32).round() as i32)
                        .clamp((left + 2).min(out_w as i32), out_w as i32);
                    let bottom = (((tf.y + tf.height) * out_h as f32).round() as i32)
                        .clamp((top + 2).min(out_h as i32), out_h as i32);
                    overlays.push(GpuOverlaySpec {
                        layer_id: layer.id,
                        dest: GpuVideoRect {
                            left,
                            top,
                            right,
                            bottom,
                        },
                        opacity: tf.opacity,
                    });
                }
                LayerKind::SolidColor { .. } => {}
            }
        }

        let privacy_shield_game = if self.privacy_shield_enabled
            && !self.privacy_shield_game.trim().is_empty()
        {
            Some(self.privacy_shield_game.trim().to_owned())
        } else {
            None
        };

        GpuDirectSceneState {
            primary_capture,
            dxgi_monitor_index,
            privacy_shield_game,
            primary_transform,
            overlays,
        }
    }

    /// Pushes the latest scene layout & active capture consumer into any live GPU-Direct streams.
    fn sync_gpu_direct_streams(&self) {
        if let Some(sess) = &self.stream_session_landscape
            && sess.is_gpu_direct()
        {
            sess.update_gpu_scene(self.build_gpu_direct_scene_state(CanvasTarget::Landscape));
        }
        if let Some(sess) = &self.stream_session_vertical
            && sess.is_gpu_direct()
        {
            sess.update_gpu_scene(self.build_gpu_direct_scene_state(CanvasTarget::Vertical));
        }
    }

    fn push_overlay_to_gpu_streams(&self, upload: &GpuOverlayUpload) {
        if let Some(sess) = &self.stream_session_landscape
            && sess.is_gpu_direct()
        {
            sess.upsert_gpu_overlay(upload.clone());
        }
        if let Some(sess) = &self.stream_session_vertical
            && sess.is_gpu_direct()
        {
            sess.upsert_gpu_overlay(upload.clone());
        }
    }

    fn trigger_twitch_broadcast_sync(&mut self) {
        let token = self.twitch_oauth_draft.trim().to_owned();
        if token.is_empty() {
            self.twitch_sync_status = Some(
                "Need Twitch Auth token with 'channel:manage:broadcast' to auto-update Twitch."
                    .to_owned(),
            );
            return;
        }
        let tags: Vec<String> = self
            .broadcast_info
            .tags
            .split(',')
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        let update = TwitchBroadcastUpdate {
            title: self.broadcast_info.title_for(StreamPlatform::Twitch).to_owned(),
            category: self
                .broadcast_info
                .category_for(StreamPlatform::Twitch)
                .to_owned(),
            tags,
            language: self.broadcast_info.language.clone(),
        };
        let (tx, rx) = mpsc::channel();
        self.twitch_sync_rx = Some(rx);
        self.twitch_sync_status = Some("Updating Twitch title & category...".to_owned());
        thread::Builder::new()
            .name("vantacast-twitch-sync".to_owned())
            .spawn(move || {
                let res = sync_twitch_broadcast_info(&token, &update);
                let _ = tx.send(res);
            })
            .ok();
    }

    fn drain_twitch_sync(&mut self) {
        let result = if let Some(rx) = &self.twitch_sync_rx {
            rx.try_recv().ok()
        } else {
            None
        };
        if let Some(res) = result {
            self.twitch_sync_rx = None;
            match res {
                Ok(ok) => {
                    let game_part = ok
                        .resolved_game
                        .as_deref()
                        .map(|g| format!(" [{g}]"))
                        .unwrap_or_default();
                    let msg = format!("Synced Twitch (@{}){game_part}", ok.channel_login);
                    self.twitch_sync_status = Some(msg.clone());
                    self.toast(msg.clone());
                    self.push_activity(UnifiedActivityEvent {
                        platform: ChatPlatform::Twitch,
                        kind: ActivityKind::System,
                        user: "Twitch".to_owned(),
                        action: msg,
                        age: "now".to_owned(),
                    });
                }
                Err(err) => {
                    self.twitch_sync_status = Some(err.clone());
                    self.toast(err);
                }
            }
        }
    }

    fn open_go_live_modal(&mut self) {
        self.show_output_popover = false;
        self.output_popover_spring.set_target(0.0, self.reduced_motion);
        self.show_framing_popover = false;
        self.framing_popover_spring.set_target(0.0, self.reduced_motion);
        self.show_hud_popover = false;
        self.hud_popover_spring.set_target(0.0, self.reduced_motion);
        self.close_fast_connect();
        self.show_settings_modal = false;

        self.show_go_live_modal = true;
        self.go_live_just_opened = true;
        self.go_live_spring.set_target(1.0, self.reduced_motion);
    }

    fn close_go_live_modal(&mut self) {
        self.show_go_live_modal = false;
        self.go_live_just_opened = false;
        self.go_live_spring.set_target(0.0, self.reduced_motion);
    }

    fn start_stream(&mut self) {
        if self.is_streaming() {
            return;
        }

        let enabled_ready: Vec<StreamTarget> = self
            .stream_targets
            .iter()
            .filter(|t| t.enabled && !t.stream_key.trim().is_empty())
            .cloned()
            .collect();

        if enabled_ready.is_empty() {
            self.open_fast_connect(FastConnectTab::StreamKeys, None);
            self.toast("Click 'Get Key' to open your platform settings, then click 'Paste Key'");
            return;
        }

        let _ = self.save_studio_config();
        if !self.capturing_enabled {
            self.start_capture();
        }

        let landscape_targets: Vec<StreamTarget> = enabled_ready
            .iter()
            .filter(|t| t.canvas == CanvasTarget::Landscape)
            .cloned()
            .collect();
        let vertical_targets: Vec<StreamTarget> = enabled_ready
            .iter()
            .filter(|t| t.canvas == CanvasTarget::Vertical)
            .cloned()
            .collect();

        let mut started_platforms = 0usize;
        let mut encoders_started = 0usize;
        let mut gpu_direct_active = false;
        let cached_overlays: Vec<GpuOverlayUpload> =
            self.overlay_pixel_cache.values().cloned().collect();

        if !landscape_targets.is_empty() {
            let dim = self.landscape_res.dimensions();
            let mut cfg = Mp4EncoderConfig::high_quality(dim[0], dim[1], self.output_fps);
            cfg.video_bitrate_bps = self.stream_bitrate_kbps.clamp(1500, 15_000) * 1000;
            let (mut sink_id, audio_rx) = match &self.audio_mixer {
                Some(m) => {
                    let (id, rx) = m.attach_sink();
                    (Some(id), Some(rx))
                }
                None => (None, None),
            };
            let n = landscape_targets.len();
            let gpu_scene = self.build_gpu_direct_scene_state(CanvasTarget::Landscape);
            let start_res = match MultiStreamSession::start_gpu_direct(
                landscape_targets.clone(),
                cfg,
                audio_rx,
                self.stream_delay_secs,
                self.master_clock,
                gpu_scene,
                cached_overlays.clone(),
            ) {
                Ok(session) => Ok(session),
                Err(_) => {
                    // Transparent fallback for older GPUs without D3D11-aware Hardware MFT
                    if let (Some(id), Some(m)) = (sink_id.take(), &self.audio_mixer) {
                        m.detach_sink(id);
                    }
                    let (fb_sink_id, fb_audio_rx) = match &self.audio_mixer {
                        Some(m) => {
                            let (id, rx) = m.attach_sink();
                            (Some(id), Some(rx))
                        }
                        None => (None, None),
                    };
                    sink_id = fb_sink_id;
                    MultiStreamSession::start(
                        landscape_targets,
                        cfg,
                        fb_audio_rx,
                        self.stream_delay_secs,
                    )
                }
            };
            match start_res {
                Ok(session) => {
                    gpu_direct_active |= session.is_gpu_direct();
                    self.stream_audio_sink_landscape = sink_id;
                    self.stream_session_landscape = Some(session);
                    started_platforms += n;
                    encoders_started += 1;
                }
                Err(err) => {
                    if let (Some(id), Some(m)) = (sink_id, &self.audio_mixer) {
                        m.detach_sink(id);
                    }
                    self.capture_error = Some(format!("16:9 stream start failed: {err}"));
                }
            }
        }

        if !vertical_targets.is_empty() {
            let dim = self.vertical_res.dimensions();
            let mut cfg = Mp4EncoderConfig::high_quality(dim[0], dim[1], self.output_fps);
            cfg.video_bitrate_bps = self.stream_bitrate_kbps.clamp(1500, 15_000) * 1000;
            let (mut sink_id, audio_rx) = match &self.audio_mixer {
                Some(m) => {
                    let (id, rx) = m.attach_sink();
                    (Some(id), Some(rx))
                }
                None => (None, None),
            };
            let n = vertical_targets.len();
            let gpu_scene = self.build_gpu_direct_scene_state(CanvasTarget::Vertical);
            let start_res = match MultiStreamSession::start_gpu_direct(
                vertical_targets.clone(),
                cfg,
                audio_rx,
                self.stream_delay_secs,
                self.master_clock,
                gpu_scene,
                cached_overlays,
            ) {
                Ok(session) => Ok(session),
                Err(_) => {
                    if let (Some(id), Some(m)) = (sink_id.take(), &self.audio_mixer) {
                        m.detach_sink(id);
                    }
                    let (fb_sink_id, fb_audio_rx) = match &self.audio_mixer {
                        Some(m) => {
                            let (id, rx) = m.attach_sink();
                            (Some(id), Some(rx))
                        }
                        None => (None, None),
                    };
                    sink_id = fb_sink_id;
                    MultiStreamSession::start(
                        vertical_targets,
                        cfg,
                        fb_audio_rx,
                        self.stream_delay_secs,
                    )
                }
            };
            match start_res {
                Ok(session) => {
                    gpu_direct_active |= session.is_gpu_direct();
                    self.stream_audio_sink_vertical = sink_id;
                    self.stream_session_vertical = Some(session);
                    started_platforms += n;
                    encoders_started += 1;
                }
                Err(err) => {
                    if let (Some(id), Some(m)) = (sink_id, &self.audio_mixer) {
                        m.detach_sink(id);
                    }
                    self.capture_error = Some(format!("9:16 vertical stream start failed: {err}"));
                }
            }
        }

        if started_platforms > 0 {
            self.sync_capture_pause_state();
            // Auto-connect saved live chat for every enabled platform going live!
            let active_platforms: Vec<StreamPlatform> = self
                .stream_targets
                .iter()
                .filter(|t| t.enabled && !t.stream_key.trim().is_empty())
                .map(|t| t.platform)
                .collect();
            for plat in active_platforms {
                self.auto_connect_chat_for_platform(plat);
            }
            let mode_note = match (encoders_started == 2, gpu_direct_active) {
                (true, true) => "Dual Output: Zero-Copy GPU-Direct 16:9 + 9:16",
                (true, false) => "Dual Output: separate 16:9 + 9:16 hardware encodes",
                (false, true) => "Zero-Copy GPU-Direct hardware encode",
                (false, false) => "single hardware encode",
            };
            let delay_note = if self.stream_delay_secs > 0 {
                format!(" · {}s anti-snipe delay", self.stream_delay_secs)
            } else {
                String::new()
            };
            self.toast(format!(
                "Multi-stream started ({} platform{}, {}{})",
                started_platforms,
                if started_platforms == 1 { "" } else { "s" },
                if encoders_started == 2 { "Dual 16:9 + 9:16" } else { "Single Canvas" },
                delay_note,
            ));
            self.push_activity(UnifiedActivityEvent {
                platform: ChatPlatform::System,
                kind: ActivityKind::System,
                user: "Stream".to_owned(),
                action: format!(
                    "Live: \"{}\" [{}] · {} platform{} ({})",
                    self.broadcast_info.title.trim(),
                    self.broadcast_info.category.trim(),
                    started_platforms,
                    if started_platforms == 1 { "" } else { "s" },
                    mode_note
                ),
                age: "now".to_owned(),
            });
        }
    }

    fn add_image_overlay_from_path(&mut self, raw_path: String) -> bool {
        let path_str = raw_path.trim().trim_matches('"').to_owned();
        if path_str.is_empty() {
            return false;
        }
        let id = self.next_id;
        self.next_id += 1;
        let fname = Path::new(&path_str)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Image Overlay")
            .to_owned();

        if let (Some(state), Some(comp)) = (&self.wgpu_state, &mut self.compositor) {
            match comp.load_image_layer_rgba(
                &state.device,
                &state.queue,
                id,
                Path::new(&path_str),
            ) {
                Ok((w, h, rgba)) => {
                    let upload = GpuOverlayUpload {
                        layer_id: id,
                        width: w,
                        height: h,
                        rgba,
                    };
                    self.push_overlay_to_gpu_streams(&upload);
                    self.overlay_pixel_cache.insert(id, upload);
                }
                Err(err) => {
                    self.capture_error = Some(err.to_string());
                    return false;
                }
            }
        }

        let layer = Layer {
            id,
            name: fname.clone(),
            kind: LayerKind::ImageOverlay { path: path_str },
            transform: LayerTransform::from_box(0.72, 0.05, 0.24, 0.24, 1.0, 0.03),
            vertical_transform: None,
            visible: true,
            visible_vertical: true,
            locked: false,
        };
        if let Some(scene) = self.scenes.get_mut(self.active_scene) {
            scene.layers.push(layer);
        }
        self.selected_layer_id = Some(id);
        self.image_path_draft.clear();
        self.canvas_dirty = true;
        self.sync_scene_captures();
        self.toast(format!("Added image overlay: {fname}"));
        true
    }

    fn spawn_image_file_picker(&mut self, auto_add: bool) {
        if self.image_picker_rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.image_picker_rx = Some(rx);
        let _ = thread::Builder::new()
            .name("rustcast-image-picker".to_owned())
            .spawn(move || {
                let picked = connect::pick_image_file_dialog();
                let _ = tx.send((picked, auto_add));
            });
    }

    fn drain_image_file_picker(&mut self) {
        let mut finished: Option<(Option<String>, bool)> = None;
        let mut disconnected = false;
        if let Some(rx) = &self.image_picker_rx {
            match rx.try_recv() {
                Ok(res) => finished = Some(res),
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => disconnected = true,
            }
        }
        if finished.is_some() || disconnected {
            self.image_picker_rx = None;
        }
        if let Some((Some(path), auto_add)) = finished {
            if auto_add {
                if self.add_image_overlay_from_path(path) {
                    self.add_source_submitted = true;
                    self.close_add_source_modal(true);
                }
            } else {
                self.image_path_draft = path;
            }
        }
    }

    fn start_test_stream(&mut self) {
        if self.is_streaming() {
            return;
        }
        let _ = self.save_studio_config();
        if !self.capturing_enabled {
            self.start_capture();
        }

        let dim = self.landscape_res.dimensions();
        let mut cfg = Mp4EncoderConfig::high_quality(dim[0], dim[1], self.output_fps);
        cfg.video_bitrate_bps = self.stream_bitrate_kbps.clamp(1500, 15_000) * 1000;

        let test_target = StreamTarget {
            id: 999_999,
            platform: StreamPlatform::Custom,
            name: "Private Test".to_owned(),
            ingest_url: PRIVATE_TEST_INGEST_URL.to_owned(),
            stream_key: "private-benchmark".to_owned(),
            enabled: true,
            canvas: CanvasTarget::Landscape,
        };
        let (mut sink_id, audio_rx) = match &self.audio_mixer {
            Some(m) => {
                let (id, rx) = m.attach_sink();
                (Some(id), Some(rx))
            }
            None => (None, None),
        };
        let cached_overlays: Vec<GpuOverlayUpload> =
            self.overlay_pixel_cache.values().cloned().collect();
        let gpu_scene = self.build_gpu_direct_scene_state(CanvasTarget::Landscape);

        let start_res = match MultiStreamSession::start_gpu_direct(
            vec![test_target.clone()],
            cfg,
            audio_rx,
            0,
            self.master_clock,
            gpu_scene,
            cached_overlays,
        ) {
            Ok(session) => Ok(session),
            Err(_) => {
                if let (Some(id), Some(m)) = (sink_id.take(), &self.audio_mixer) {
                    m.detach_sink(id);
                }
                let (fb_sink_id, fb_audio_rx) = match &self.audio_mixer {
                    Some(m) => {
                        let (id, rx) = m.attach_sink();
                        (Some(id), Some(rx))
                    }
                    None => (None, None),
                };
                sink_id = fb_sink_id;
                MultiStreamSession::start(vec![test_target], cfg, fb_audio_rx, 0)
            }
        };

        match start_res {
            Ok(session) => {
                let gpu_direct = session.is_gpu_direct();
                self.stream_audio_sink_landscape = sink_id;
                self.stream_session_landscape = Some(session);
                self.test_stream_active = true;
                self.sync_capture_pause_state();
                self.toast(if gpu_direct {
                    "Private Test Stream active (GPU-Direct, not public, no VOD)"
                } else {
                    "Private Test Stream active (not public, no VOD)"
                });
                self.push_activity(UnifiedActivityEvent {
                    platform: ChatPlatform::System,
                    kind: ActivityKind::System,
                    user: "Test Stream".to_owned(),
                    action: format!(
                        "Private benchmark running ({}x{} @ {}fps · {} kbps · no VOD)",
                        dim[0], dim[1], self.output_fps, self.stream_bitrate_kbps
                    ),
                    age: "now".to_owned(),
                });
            }
            Err(err) => {
                if let (Some(id), Some(m)) = (sink_id, &self.audio_mixer) {
                    m.detach_sink(id);
                }
                self.capture_error = Some(format!("Private test stream failed: {err}"));
            }
        }
    }

    fn stop_stream(&mut self) {
        let was_test = self.test_stream_active;
        self.test_stream_active = false;
        if let Some(id) = self.stream_audio_sink_landscape.take()
            && let Some(mixer) = &self.audio_mixer
        {
            mixer.detach_sink(id);
        }
        if let Some(id) = self.stream_audio_sink_vertical.take()
            && let Some(mixer) = &self.audio_mixer
        {
            mixer.detach_sink(id);
        }
        let mut stopped = false;
        if let Some(session) = self.stream_session_landscape.take() {
            session.stop();
            stopped = true;
        }
        if let Some(session) = self.stream_session_vertical.take() {
            session.stop();
            stopped = true;
        }
        if stopped {
            self.last_stream_target_states.clear();
            self.sync_capture_pause_state();
            self.toast(if was_test {
                "Private Test Stream stopped"
            } else {
                "Stream ended"
            });
            self.push_activity(UnifiedActivityEvent {
                platform: ChatPlatform::System,
                kind: ActivityKind::System,
                user: if was_test { "Test Stream" } else { "Stream" }.to_owned(),
                action: if was_test {
                    "Private benchmark stopped".to_owned()
                } else {
                    "Broadcast stopped".to_owned()
                },
                age: "now".to_owned(),
            });
        }
    }

    fn push_activity(&mut self, ev: UnifiedActivityEvent) {
        self.activities.insert(0, ev);
        if self.activities.len() > 30 {
            self.activities.truncate(30);
        }
    }

    fn push_chat_message(&mut self, msg: UnifiedChatMessage) {
        self.chat_messages.push(msg);
        if self.chat_messages.len() > 250 {
            let drain = self.chat_messages.len() - 250;
            self.chat_messages.drain(0..drain);
        }
    }

    /// Monitors every active RTMP stream target and alerts immediately on disconnects, stalls,
    /// key rejections, or live recovery so VantaCast never falsely reports a dropped stream as LIVE.
    /// Resolves the Twitch `login` username from a pasted OAuth token on a background thread
    /// and automatically saves & connects Twitch live chat once discovered.
    fn trigger_twitch_login_resolve(&mut self) {
        let token = self.twitch_oauth_draft.trim().to_owned();
        if token.is_empty() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.twitch_login_rx = Some(rx);
        let _ = thread::Builder::new()
            .name("vantacast-twitch-login".to_owned())
            .spawn(move || {
                let _ = tx.send(resolve_twitch_login_from_token(&token));
            });
    }

    fn drain_twitch_login_resolve(&mut self) {
        let result = if let Some(rx) = &self.twitch_login_rx {
            rx.try_recv().ok()
        } else {
            None
        };
        if let Some(res) = result {
            self.twitch_login_rx = None;
            if let Ok(login) = res {
                if self.twitch_channel_draft.trim().is_empty() {
                    self.twitch_channel_draft = login.clone();
                }
                if self.twitch_username_draft.trim().is_empty() {
                    self.twitch_username_draft = login.clone();
                }
                self.auto_connect_chat = true;
                let _ = self.chat_manager.connect_twitch(
                    &self.twitch_channel_draft,
                    Some(&self.twitch_username_draft),
                    Some(&self.twitch_oauth_draft),
                );
                let _ = self.save_studio_config();
                self.toast(format!("Auto-connected & saved Twitch chat (#{login})"));
            }
        }
    }

    /// Automatically connects & persists live chat whenever a platform stream key or channel is linked.
    fn auto_connect_chat_for_platform(&mut self, platform: StreamPlatform) {
        match platform {
            StreamPlatform::Twitch => {
                if !self.twitch_channel_draft.trim().is_empty() {
                    self.auto_connect_chat = true;
                    let user_opt = (!self.twitch_username_draft.trim().is_empty())
                        .then_some(self.twitch_username_draft.as_str());
                    let oauth_opt = (!self.twitch_oauth_draft.trim().is_empty())
                        .then_some(self.twitch_oauth_draft.as_str());
                    if matches!(
                        self.chat_manager.twitch_status(),
                        PlatformConnectionState::Disconnected
                    ) {
                        let _ = self.chat_manager.connect_twitch(
                            &self.twitch_channel_draft,
                            user_opt,
                            oauth_opt,
                        );
                    }
                    let _ = self.save_studio_config();
                } else if !self.twitch_oauth_draft.trim().is_empty() {
                    self.auto_connect_chat = true;
                    self.trigger_twitch_login_resolve();
                }
            }
            StreamPlatform::YouTube => {
                if !self.youtube_channel_draft.trim().is_empty() {
                    self.auto_connect_chat = true;
                    if matches!(
                        self.chat_manager.youtube_status(),
                        PlatformConnectionState::Disconnected
                    ) {
                        let _ = self.chat_manager.connect_youtube(&self.youtube_channel_draft);
                    }
                    let _ = self.save_studio_config();
                }
            }
            StreamPlatform::Kick => {
                if !self.kick_channel_draft.trim().is_empty() {
                    self.auto_connect_chat = true;
                    if matches!(
                        self.chat_manager.kick_status(),
                        PlatformConnectionState::Disconnected
                    ) {
                        let _ = self.chat_manager.connect_kick(&self.kick_channel_draft);
                    }
                    let _ = self.save_studio_config();
                }
            }
            StreamPlatform::TikTok | StreamPlatform::Custom => {}
        }
    }

    fn monitor_stream_health(&mut self) {
        if !self.is_streaming() {
            self.last_stream_target_states.clear();
            return;
        }
        let now = Instant::now();
        if now.saturating_duration_since(self.last_stream_health_check) < Duration::from_millis(250) {
            return;
        }
        self.last_stream_health_check = now;

        let mut snapshots = Vec::new();
        for sess in [
            self.stream_session_landscape.as_ref(),
            self.stream_session_vertical.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            snapshots.extend(sess.stats().targets);
        }

        for t in snapshots {
            let prev = self.last_stream_target_states.get(&t.id).cloned();
            if prev.as_ref() == Some(&t.state) {
                continue;
            }
            let chat_plat = match t.platform {
                StreamPlatform::Twitch => ChatPlatform::Twitch,
                StreamPlatform::TikTok => ChatPlatform::TikTok,
                StreamPlatform::YouTube => ChatPlatform::YouTube,
                StreamPlatform::Kick => ChatPlatform::Kick,
                StreamPlatform::Custom => ChatPlatform::System,
            };
            match &t.state {
                TargetState::BufferingDelay {
                    remaining_secs: _,
                    total_secs,
                } => {
                    if !matches!(prev, Some(TargetState::BufferingDelay { .. })) {
                        self.push_activity(UnifiedActivityEvent {
                            platform: chat_plat,
                            kind: ActivityKind::System,
                            user: t.name.clone(),
                            action: format!(
                                "Buffering {}s anti-snipe stream delay (0 ms game lag)",
                                total_secs
                            ),
                            age: "now".to_owned(),
                        });
                    }
                }
                TargetState::Live => {
                    self.push_activity(UnifiedActivityEvent {
                        platform: chat_plat,
                        kind: ActivityKind::System,
                        user: t.name.clone(),
                        action: "Stream LIVE — video keyframes flowing".to_owned(),
                        age: "now".to_owned(),
                    });
                }
                TargetState::Reconnecting(reason) => {
                    let msg = format!("{} disconnected ({reason}) — retrying...", t.name);
                    self.toast(msg.clone());
                    self.push_activity(UnifiedActivityEvent {
                        platform: chat_plat,
                        kind: ActivityKind::System,
                        user: t.name.clone(),
                        action: format!("Disconnected: {reason}"),
                        age: "now".to_owned(),
                    });
                }
                TargetState::Error(reason) => {
                    let msg = format!("{} stream error: {reason}", t.name);
                    self.toast(msg.clone());
                    self.push_activity(UnifiedActivityEvent {
                        platform: chat_plat,
                        kind: ActivityKind::System,
                        user: t.name.clone(),
                        action: format!("Error: {reason}"),
                        age: "now".to_owned(),
                    });
                }
                _ => {}
            }
            self.last_stream_target_states.insert(t.id, t.state);
        }
    }

    fn drain_chat_events(&mut self) {
        for ev in self.chat_manager.drain_events() {
            match ev {
                ChatEvent::Message(msg) => self.push_chat_message(msg),
                ChatEvent::Activity(act) => self.push_activity(act),
                ChatEvent::Status { platform, state } => {
                    if let PlatformConnectionState::Connected(detail) = state {
                        let action = format!("Connected ({detail})");
                        let duplicate = self
                            .activities
                            .first()
                            .map(|a| a.platform == platform && a.action == action)
                            .unwrap_or(false);
                        if !duplicate {
                            self.push_activity(UnifiedActivityEvent {
                                platform,
                                kind: ActivityKind::System,
                                user: platform.label().to_owned(),
                                action,
                                age: "now".to_owned(),
                            });
                        }
                    }
                }
            }
        }
    }

    fn start_recording(&mut self) {
        if self.recording_session.is_some() {
            return;
        }
        if !self.capturing_enabled {
            self.start_capture();
        }
        let dim = self.landscape_res.dimensions();
        let cfg = Mp4EncoderConfig::high_quality(dim[0], dim[1], self.output_fps);
        let out_path = make_timestamped_mp4_path(&self.recordings_dir, "vantacast");
        let (sink_id, audio_rx) = match &self.audio_mixer {
            Some(m) => {
                let (id, rx) = m.attach_sink();
                (Some(id), Some(rx))
            }
            None => (None, None),
        };

        match RecordingSession::start(out_path.clone(), cfg, audio_rx) {
            Ok(session) => {
                self.recording_audio_sink_id = sink_id;
                self.recording_session = Some(session);
                self.toast(format!(
                    "Recording started ({})",
                    out_path.file_name().and_then(|s| s.to_str()).unwrap_or("mp4")
                ));
            }
            Err(err) => {
                if let (Some(id), Some(m)) = (sink_id, &self.audio_mixer) {
                    m.detach_sink(id);
                }
                self.capture_error = Some(format!("Failed to start recording: {err}"));
            }
        }
    }

    fn stop_recording(&mut self) {
        if let Some(id) = self.recording_audio_sink_id.take()
            && let Some(mixer) = &self.audio_mixer
        {
            mixer.detach_sink(id);
        }
        if let Some(session) = self.recording_session.take() {
            match session.stop() {
                Ok(path) => {
                    let name = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("recording.mp4")
                        .to_owned();
                    self.toast(format!("Saved recording: {}", name));
                    self.push_activity(UnifiedActivityEvent {
                        platform: ChatPlatform::System,
                        kind: ActivityKind::System,
                        user: "Recorder".to_owned(),
                        action: format!("Saved {}", name),
                        age: "now".to_owned(),
                    });
                }
                Err(err) => {
                    self.capture_error = Some(format!("Recording finalize error: {err}"));
                }
            }
        }
    }

    fn arm_replay_buffer(&mut self) {
        if self.replay_session.is_some() {
            return;
        }
        if !self.capturing_enabled {
            self.start_capture();
        }
        let dim = self.landscape_res.dimensions();
        let cfg = Mp4EncoderConfig::high_quality(dim[0], dim[1], self.output_fps);
        let temp_path = make_timestamped_mp4_path(&self.recordings_dir, ".clip_buf");
        let (sink_id, audio_rx) = match &self.audio_mixer {
            Some(m) => {
                let (id, rx) = m.attach_sink();
                (Some(id), Some(rx))
            }
            None => (None, None),
        };

        match RecordingSession::start(temp_path.clone(), cfg, audio_rx) {
            Ok(session) => {
                self.replay_audio_sink_id = sink_id;
                self.replay_temp_path = Some(temp_path);
                self.replay_session = Some(session);
                self.toast("Save Last 30s enabled — click Save Last 30s anytime!");
            }
            Err(err) => {
                if let (Some(id), Some(m)) = (sink_id, &self.audio_mixer) {
                    m.detach_sink(id);
                }
                self.capture_error = Some(format!("Clip buffer error: {err}"));
            }
        }
    }

    fn save_replay_clip(&mut self) {
        if let Some(id) = self.replay_audio_sink_id.take()
            && let Some(mixer) = &self.audio_mixer
        {
            mixer.detach_sink(id);
        }
        if let Some(session) = self.replay_session.take() {
            let temp_path = self.replay_temp_path.take();
            match session.stop() {
                Ok(finished_tmp) => {
                    let final_path = make_timestamped_mp4_path(&self.recordings_dir, "clip30s");
                    let saved = if std::fs::rename(&finished_tmp, &final_path).is_ok() {
                        final_path
                    } else {
                        finished_tmp
                    };
                    let name = saved
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("clip30s.mp4")
                        .to_owned();
                    self.toast(format!("Saved clip: {}", name));
                    self.push_activity(UnifiedActivityEvent {
                        platform: ChatPlatform::System,
                        kind: ActivityKind::System,
                        user: "Clip".to_owned(),
                        action: format!("Saved {}", name),
                        age: "now".to_owned(),
                    });
                    self.arm_replay_buffer();
                }
                Err(err) => {
                    if let Some(p) = temp_path {
                        let _ = std::fs::remove_file(p);
                    }
                    self.capture_error = Some(format!("Clip save failed: {err}"));
                }
            }
        } else {
            self.arm_replay_buffer();
        }
    }

    fn stop_replay_buffer_discard(&mut self) {
        if let Some(id) = self.replay_audio_sink_id.take()
            && let Some(mixer) = &self.audio_mixer
        {
            mixer.detach_sink(id);
        }
        if let Some(session) = self.replay_session.take() {
            let _ = session.stop();
        }
        if let Some(tmp) = self.replay_temp_path.take() {
            let _ = std::fs::remove_file(tmp);
        }
    }

    fn start_capture(&mut self) {
        self.capturing_enabled = true;
        self.capture_error = None;
        self.metrics.reset();
        self.sync_scene_captures();
    }

    fn stop_capture(&mut self) {
        self.stop_stream();
        self.stop_recording();
        self.stop_replay_buffer_discard();
        self.capturing_enabled = false;
        for (layer_id, cap) in self.active_captures.drain() {
            cap.session.stop();
            if let Some(comp) = &mut self.compositor {
                comp.remove_layer_texture(layer_id);
            }
        }
        // Clear any remaining stale Display/Window capture textures across scenes
        if let Some(comp) = &mut self.compositor {
            for scene in &self.scenes {
                for layer in &scene.layers {
                    if matches!(
                        layer.kind,
                        LayerKind::DisplayCapture { .. } | LayerKind::WindowCapture { .. }
                    ) {
                        comp.remove_layer_texture(layer.id);
                    }
                }
            }
        }
        self.metrics.reset();
        self.canvas_dirty = true;
    }

    /// Ensures only capture-backed layers in the active scene have running WGC sessions,
    /// and syncs background Web Extension / Browser Source URL workers.
    fn sync_scene_captures(&mut self) {
        self.canvas_dirty = true;
        self.sync_scene_web_overlays();
        if !self.capturing_enabled {
            return;
        }
        let Some(scene) = self.scenes.get(self.active_scene) else {
            return;
        };

        let needed_ids: Vec<u64> = scene
            .layers
            .iter()
            .filter(|l| {
                l.visible
                    && matches!(
                        l.kind,
                        LayerKind::DisplayCapture { .. } | LayerKind::WindowCapture { .. }
                    )
            })
            .map(|l| l.id)
            .collect();

        // Stop captures for layers not visible in the active scene
        let stale: Vec<u64> = self
            .active_captures
            .keys()
            .copied()
            .filter(|id| !needed_ids.contains(id))
            .collect();
        for id in stale {
            if let Some(cap) = self.active_captures.remove(&id) {
                cap.session.stop();
            }
            if let Some(comp) = &mut self.compositor {
                comp.remove_layer_texture(id);
            }
        }

        // Start captures for newly active layers
        let layers_snapshot: Vec<(u64, LayerKind)> = scene
            .layers
            .iter()
            .filter(|l| needed_ids.contains(&l.id) && !self.active_captures.contains_key(&l.id))
            .map(|l| (l.id, l.kind.clone()))
            .collect();

        let capture_interval_ms = if self.output_fps <= 30 { 32 } else { 15 };
        for (layer_id, kind) in layers_snapshot {
            let (producer, consumer) = LatestFrameMailbox::new();
            consumer.set_preview_paused(self.gaming_mode);
            consumer.set_min_interval_ms(capture_interval_ms);

            let res = match kind {
                LayerKind::DisplayCapture { monitor_index } => {
                    CaptureSession::start_monitor(monitor_index, producer)
                }
                LayerKind::WindowCapture { hwnd, .. } => {
                    CaptureSession::start_window(hwnd, producer)
                }
                _ => continue,
            };

            match res {
                Ok(session) => {
                    self.active_captures
                        .insert(layer_id, ActiveCapture { session, consumer });
                }
                Err(err) => {
                    self.capture_error = Some(err.to_string());
                }
            }
        }
        self.sync_capture_pause_state();
        self.sync_gpu_direct_streams();
    }

    /// Starts/stops background Web Extension URL workers for visible `WebOverlay` layers in the active scene.
    fn sync_scene_web_overlays(&mut self) {
        let Some(scene) = self.scenes.get(self.active_scene) else {
            return;
        };

        let needed: Vec<(u64, String, u32, u32, u32)> = scene
            .layers
            .iter()
            .filter_map(|l| {
                if !l.visible && !l.visible_vertical {
                    return None;
                }
                if let LayerKind::WebOverlay {
                    url,
                    width,
                    height,
                    refresh_secs,
                } = &l.kind
                {
                    Some((l.id, url.clone(), *width, *height, *refresh_secs))
                } else {
                    None
                }
            })
            .collect();

        let needed_ids: Vec<u64> = needed.iter().map(|(id, ..)| *id).collect();
        let stale: Vec<u64> = self
            .web_overlay_workers
            .keys()
            .copied()
            .filter(|id| !needed_ids.contains(id))
            .collect();
        for id in stale {
            if let Some(w) = self.web_overlay_workers.remove(&id) {
                w.stop();
            }
        }

        for (id, url, width, height, refresh_secs) in needed {
            if self.web_overlay_workers.contains_key(&id) {
                continue;
            }
            match WebOverlayWorker::start_with_game_pause(
                id,
                url,
                width,
                height,
                refresh_secs,
                self.web_overlay_tx.clone(),
                Arc::clone(&self.web_overlay_game_paused),
            ) {
                Ok(worker) => {
                    self.web_overlay_workers.insert(id, worker);
                }
                Err(err) => {
                    self.capture_error = Some(format!("Web extension overlay error: {err}"));
                }
            }
        }
    }

    /// Returns `true` when Gaming Mode is manually enabled OR Auto-Game-Focus detected
    /// that VantaCast is behind a game window (e.g. Valorant on 1 monitor).
    fn effective_gaming_mode(&self) -> bool {
        self.gaming_mode || (self.auto_gaming_mode && !self.app_is_foreground)
    }

    fn set_gaming_mode(&mut self, enabled: bool) {
        self.gaming_mode = enabled;
        self.sync_capture_pause_state();
    }

    fn sync_capture_pause_state(&self) {
        // When streaming via Zero-Copy GPU-Direct and tabbed into a game, `needs_wgpu_output()` is
        // `false`, so WGC skips 100% of CPU staging copies & BGRA->RGBA swizzles and ONLY executes
        // its 0.02 ms VRAM-to-VRAM DXGI shared texture copy!
        let pause_preview = self.effective_gaming_mode() && !self.needs_wgpu_output();
        for cap in self.active_captures.values() {
            if cap.consumer.is_preview_paused() != pause_preview {
                cap.consumer.set_preview_paused(pause_preview);
            }
        }
    }

    fn poll_and_composite(&mut self) {
        let output_active = self.is_output_active();
        let need_wgpu_out = self.needs_wgpu_output();
        let eff_gaming = self.effective_gaming_mode();
        self.sync_capture_pause_state();

        // Keep GPU-Direct streams synced whenever scene/layers changed or user is dragging
        if self.is_streaming() && (self.canvas_dirty || self.dragging_layer) {
            self.sync_gpu_direct_streams();
        }

        // Always drain rare WebOverlay renders so GPU-Direct VRAM overlays update even in Gaming Mode
        let mut web_err_toast: Option<String> = None;
        let mut any_frame_updated = false;
        while let Ok(web_frame) = self.web_overlay_rx.try_recv() {
            if let Some(err) = web_frame.error {
                web_err_toast = Some(err);
                continue;
            }
            if web_frame.width == 0 || web_frame.height == 0 || web_frame.rgba.is_empty() {
                continue;
            }
            if let (Some(state), Some(comp)) = (&self.wgpu_state, &mut self.compositor) {
                comp.upload_layer_rgba(
                    &state.device,
                    &state.queue,
                    web_frame.layer_id,
                    web_frame.width,
                    web_frame.height,
                    &web_frame.rgba,
                );
            }
            let upload = GpuOverlayUpload {
                layer_id: web_frame.layer_id,
                width: web_frame.width,
                height: web_frame.height,
                rgba: web_frame.rgba,
            };
            self.push_overlay_to_gpu_streams(&upload);
            self.overlay_pixel_cache.insert(upload.layer_id, upload);
            any_frame_updated = true;
        }
        if let Some(err) = web_err_toast {
            self.status_toast = Some((err, Instant::now()));
        }

        // Zero-Copy Fast Exit: when hidden behind Valorant and no wgpu readback output is active,
        // skip 100% of wgpu texture uploads, render passes, NV12 compute shaders, and readbacks!
        if eff_gaming && !need_wgpu_out {
            self.canvas_dirty = false;
            return;
        }
        let eff_mode = self.effective_viewport_mode();
        let (Some(state), Some(comp)) = (&self.wgpu_state, &mut self.compositor) else {
            return;
        };

        let need_landscape_out = self.recording_session.is_some()
            || self.replay_session.is_some()
            || self
                .stream_session_landscape
                .as_ref()
                .is_some_and(|s| !s.is_gpu_direct());
        let need_vertical_out = self
            .stream_session_vertical
            .as_ref()
            .is_some_and(|s| !s.is_gpu_direct());

        // Pace GPU NV12 compute + readbacks strictly to target output_fps (30 or 60 FPS)
        let readback_interval =
            Duration::from_micros((1_000_000u64 / self.output_fps.max(1) as u64).saturating_sub(1500));

        // 1. Harvest any already-completed NV12 readback slots first (zero GPU stall)
        if need_landscape_out
            && let Some(rb) = &mut self.landscape_readback
            && let Some(([w, h], frame_pts)) =
                rb.harvest_ready(&state.device, &mut self.readback_scratch_landscape)
        {
            if let Some(rec) = &self.recording_session {
                rec.push_nv12_frame_slice(w, h, frame_pts, &self.readback_scratch_landscape);
            }
            if let Some(rep) = &self.replay_session {
                rep.push_nv12_frame_slice(w, h, frame_pts, &self.readback_scratch_landscape);
            }
            if let Some(stream) = &self.stream_session_landscape
                && !stream.is_gpu_direct()
            {
                stream.try_submit_nv12_frame(w, h, frame_pts, &self.readback_scratch_landscape);
            }
        }
        if let Some(stream_v) = &self.stream_session_vertical
            && !stream_v.is_gpu_direct()
            && let Some(rb) = &mut self.vertical_readback
            && let Some(([w, h], frame_pts)) =
                rb.harvest_ready(&state.device, &mut self.readback_scratch_vertical)
        {
            stream_v.try_submit_nv12_frame(w, h, frame_pts, &self.readback_scratch_vertical);
        }

        let do_land_rb = need_landscape_out
            && self.landscape_readback.is_some()
            && self.last_landscape_readback.elapsed() >= readback_interval;
        let do_vert_rb = need_vertical_out
            && self.vertical_readback.is_some()
            && self.last_vertical_readback.elapsed() >= readback_interval;

        // When hidden behind Valorant (Auto-Gaming Mode), skip texture upload & compositing completely
        // on off-ticks so zero GPU submissions or PCIe uploads happen between encode intervals!
        if eff_gaming && !do_land_rb && !do_vert_rb {
            return;
        }

        // 2. Drain newest frame from every active capture layer directly into its GPU texture
        let mut finished_ids = Vec::new();
        for (&layer_id, cap) in &self.active_captures {
            if !cap.session.is_running() {
                finished_ids.push(layer_id);
                continue;
            }
            if let Some(frame) = cap.consumer.take_latest() {
                let latency_ms = frame.captured_at.elapsed().as_secs_f64() * 1000.0;
                self.metrics.record_frame(latency_ms);
                comp.upload_layer_rgba(
                    &state.device,
                    &state.queue,
                    layer_id,
                    frame.width,
                    frame.height,
                    &frame.rgba,
                );
                cap.consumer.recycle_buffer(frame.rgba);
                any_frame_updated = true;
            }
        }

        for id in finished_ids {
            if let Some(cap) = self.active_captures.remove(&id) {
                cap.session.stop();
            }
            comp.remove_layer_texture(id);
            any_frame_updated = true;
            self.capture_error = Some("A capture target closed or disconnected.".to_owned());
        }

        // 4. Decide which canvases need compositing on this tick
        let render_landscape = if eff_gaming {
            do_land_rb
        } else {
            let need_l = eff_mode != ViewportMode::VerticalOnly || need_landscape_out;
            need_l
                && (any_frame_updated
                    || self.canvas_dirty
                    || self.dragging_layer
                    || do_land_rb)
        };
        let render_vertical = if eff_gaming {
            do_vert_rb
        } else {
            let need_v = eff_mode != ViewportMode::LandscapeOnly || need_vertical_out;
            need_v
                && (any_frame_updated
                    || self.canvas_dirty
                    || self.dragging_layer
                    || do_vert_rb)
        };

        // 5. MERGED SINGLE GPU SUBMISSION: scene composite + GPU RGBA->NV12 compute + 3.1 MB copy
        // Cuts D3D12/Vulkan kernel command-buffer submissions per second in HALF!
        if render_landscape || render_vertical || do_land_rb || do_vert_rb {
            let mut encoder = state
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("vantacast_frame_encoder"),
                });

            if (render_landscape || render_vertical)
                && let Some(scene) = self.scenes.get(self.active_scene)
            {
                comp.encode_canvases(
                    &state.device,
                    &state.queue,
                    &mut encoder,
                    scene,
                    render_landscape,
                    render_vertical,
                );
                self.canvas_dirty = false;
            }

            let pts_us = if do_land_rb || do_vert_rb {
                self.master_clock.now_pts_us()
            } else {
                0
            };

            let land_slot = if do_land_rb {
                self.last_landscape_readback = Instant::now();
                self.landscape_readback
                    .as_mut()
                    .and_then(|rb| rb.encode_copy(&mut encoder, pts_us))
            } else {
                None
            };

            let vert_slot = if do_vert_rb {
                self.last_vertical_readback = Instant::now();
                self.vertical_readback
                    .as_mut()
                    .and_then(|rb| rb.encode_copy(&mut encoder, pts_us))
            } else {
                None
            };

            state.queue.submit(std::iter::once(encoder.finish()));

            if let (Some(slot), Some(rb)) = (land_slot, &mut self.landscape_readback) {
                rb.arm_map_async(slot);
            }
            if let (Some(slot), Some(rb)) = (vert_slot, &mut self.vertical_readback) {
                rb.arm_map_async(slot);
            }
        }

        if output_active {
            // Auto-roll replay buffer every 60s so temp disk usage stays tiny (~60 MB max)
            let should_roll = self
                .replay_session
                .as_ref()
                .map(|s| s.stats().elapsed_secs >= 60.0)
                .unwrap_or(false);
            if should_roll {
                self.stop_replay_buffer_discard();
                self.arm_replay_buffer();
            }
        }
    }

    fn toast(&mut self, msg: impl Into<String>) {
        self.status_toast = Some((msg.into(), Instant::now() + Duration::from_secs(4)));
        self.toast_spring.set_target(1.0, self.reduced_motion);
    }

    fn open_add_source_modal(&mut self) {
        self.monitors = list_monitors().unwrap_or_default();
        self.windows = list_windows().unwrap_or_default();
        self.show_add_source_modal = true;
        self.add_source_just_opened = true;
        self.add_source_submitted = false;
        self.add_source_focus_idx = 0;
        self.add_source_open_spring
            .set_target(1.0, self.reduced_motion);
        self.spawn_thumbnail_capture();
    }

    fn close_add_source_modal(&mut self, restore_focus: bool) {
        self.show_add_source_modal = false;
        self.add_source_just_opened = false;
        self.add_source_open_spring
            .set_target(0.0, self.reduced_motion);
        self.thumb_rx = None;
        if restore_focus {
            self.add_source_return_focus = true;
        }
    }

    fn open_fast_connect(&mut self, tab: FastConnectTab, anchor: Option<Pos2>) {
        if let Some(pos) = anchor {
            self.fast_connect_anchor = pos;
        }
        // Close competing popovers/windows so the scrim & sheet stay cleanly stacked
        self.show_output_popover = false;
        self.output_popover_spring.set_target(0.0, self.reduced_motion);
        self.show_framing_popover = false;
        self.framing_popover_spring.set_target(0.0, self.reduced_motion);
        self.show_settings_modal = false;

        self.fast_connect_tab = tab;
        self.fast_connect_tab_spring
            .set_target(tab.index() as f32, self.reduced_motion);
        self.show_fast_connect_popover = true;
        self.fast_connect_just_opened = true;
        self.fast_connect_spring.set_target(1.0, self.reduced_motion);
    }

    fn close_fast_connect(&mut self) {
        self.show_fast_connect_popover = false;
        self.fast_connect_just_opened = false;
        self.fast_connect_spring.set_target(0.0, self.reduced_motion);
    }

    fn has_active_animations(&self) -> bool {
        !self.viewport_mode_spring.is_settled()
            || !self.canvas_aspect_spring.is_settled()
            || !self.add_source_open_spring.is_settled()
            || !self.add_source_tab_spring.is_settled()
            || !self.output_popover_spring.is_settled()
            || !self.output_vres_spring.is_settled()
            || !self.output_fps_spring.is_settled()
            || !self.framing_popover_spring.is_settled()
            || !self.framing_fit_spring.is_settled()
            || !self.fast_connect_spring.is_settled()
            || !self.fast_connect_tab_spring.is_settled()
            || !self.go_live_spring.is_settled()
            || !self.go_live_mode_spring.is_settled()
            || !self.hud_popover_spring.is_settled()
            || !self.locked_reject_spring.is_settled()
            || !self.toast_spring.is_settled()
    }

    fn spawn_thumbnail_capture(&mut self) {
        self.source_thumbs.clear();
        let monitor_count = self.monitors.len();
        let hwnds: Vec<isize> = self.windows.iter().map(|w| w.hwnd).collect();
        let (tx, rx) = mpsc::channel();
        self.thumb_rx = Some(rx);

        thread::Builder::new()
            .name("rustcast-thumbs".to_owned())
            .spawn(move || {
                for idx in 0..monitor_count {
                    if let Some(img) = capture_monitor_thumbnail(idx)
                        && tx.send((ThumbKey::Monitor(idx), img)).is_err()
                    {
                        return;
                    }
                }
                for hwnd in hwnds {
                    if let Some(img) = capture_window_thumbnail(hwnd)
                        && tx.send((ThumbKey::Window(hwnd), img)).is_err()
                    {
                        return;
                    }
                }
            })
            .ok();
    }

    fn drain_thumbnails(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.thumb_rx else { return };
        let mut disconnected = false;
        for _ in 0..4 {
            match rx.try_recv() {
                Ok((key, img)) => {
                    let color_img = ColorImage::from_rgba_unmultiplied(
                        [img.width as usize, img.height as usize],
                        &img.rgba,
                    );
                    let handle = ctx.load_texture(
                        format!("src_thumb_{:?}", key),
                        color_img,
                        TextureOptions::LINEAR,
                    );
                    self.source_thumbs.insert(key, handle);
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        if disconnected {
            self.thumb_rx = None;
        }
    }

    fn draw_top_bar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("top_bar")
            .frame(
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .stroke(Stroke::new(1.0, theme::LINE))
                    .inner_margin(egui::Margin::symmetric(12, 8)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    // Brand + clear live status pills (STREAM / REC / CAPTURE / CLIP)
                    icons::draw(ui, IconKind::Bolt, 16.0, theme::ACCENT);
                    ui.label(RichText::new("VantaCast").strong().size(15.0).color(theme::INK));

                    if self.is_streaming() {
                        let mut live_n = 0usize;
                        let mut reconn_n = 0usize;
                        let mut delay_rem_max = 0u32;
                        let mut delay_tot_max = 0u32;
                        let mut active_delay_secs = 0u32;
                        let mut total_n = 0usize;
                        let mut secs_total = 0u32;
                        for sess in [
                            self.stream_session_landscape.as_ref(),
                            self.stream_session_vertical.as_ref(),
                        ]
                        .into_iter()
                        .flatten()
                        {
                            let st = sess.stats();
                            secs_total = secs_total.max(st.elapsed_secs as u32);
                            active_delay_secs = active_delay_secs.max(st.delay_secs);
                            total_n += st.targets.len();
                            for t in &st.targets {
                                match t.state {
                                    TargetState::Live => live_n += 1,
                                    TargetState::BufferingDelay {
                                        remaining_secs,
                                        total_secs,
                                    } => {
                                        delay_rem_max = delay_rem_max.max(remaining_secs);
                                        delay_tot_max = delay_tot_max.max(total_secs);
                                    }
                                    TargetState::Reconnecting(_) | TargetState::Error(_) => {
                                        reconn_n += 1;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        let dual_tag = if self.stream_session_landscape.is_some()
                            && self.stream_session_vertical.is_some()
                        {
                            "DUAL "
                        } else {
                            ""
                        };
                        let delay_tag = if active_delay_secs > 0 {
                            format!(" · {}s DELAY", active_delay_secs)
                        } else {
                            String::new()
                        };
                        let (pill_text, pill_col) = if live_n > 0 && reconn_n == 0 {
                            (
                                format!(
                                    "{}LIVE {}/{}{} · {:02}:{:02}",
                                    dual_tag,
                                    live_n,
                                    total_n,
                                    delay_tag,
                                    secs_total / 60,
                                    secs_total % 60
                                ),
                                theme::LIVE,
                            )
                        } else if live_n > 0 {
                            (
                                format!(
                                    "{}LIVE {}/{} ({} DROP){} · {:02}:{:02}",
                                    dual_tag,
                                    live_n,
                                    total_n,
                                    reconn_n,
                                    delay_tag,
                                    secs_total / 60,
                                    secs_total % 60
                                ),
                                theme::WARN,
                            )
                        } else if delay_tot_max > 0 {
                            (
                                format!(
                                    "{}DELAY BUFFERING {}s / {}s",
                                    dual_tag,
                                    delay_tot_max.saturating_sub(delay_rem_max),
                                    delay_tot_max
                                ),
                                theme::WARN,
                            )
                        } else if reconn_n > 0 {
                            (
                                format!(
                                    "RECONNECTING ({}/{}) · {:02}:{:02}",
                                    reconn_n,
                                    total_n,
                                    secs_total / 60,
                                    secs_total % 60
                                ),
                                theme::WARN,
                            )
                        } else {
                            (
                                format!(
                                    "{}CONNECTING ({}) · {:02}:{:02}",
                                    dual_tag,
                                    total_n,
                                    secs_total / 60,
                                    secs_total % 60
                                ),
                                theme::WARN,
                            )
                        };
                        egui::Frame::new()
                            .fill(Color32::from_rgba_unmultiplied(
                                pill_col.r(),
                                pill_col.g(),
                                pill_col.b(),
                                38,
                            ))
                            .stroke(Stroke::new(1.0, pill_col))
                            .corner_radius(CornerRadius::same(10))
                            .inner_margin(egui::Margin::symmetric(8, 2))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0;
                                    icons::status_dot(ui, 3.5, pill_col);
                                    ui.label(
                                        RichText::new(pill_text)
                                            .monospace()
                                            .strong()
                                            .size(11.0)
                                            .color(Color32::WHITE),
                                    );
                                });
                            });
                    }

                    if let Some(rec) = &self.recording_session {
                        let secs_total = rec.stats().elapsed_secs as u32;
                        let mins = secs_total / 60;
                        let secs = secs_total % 60;
                        egui::Frame::new()
                            .fill(Color32::from_rgba_unmultiplied(239, 68, 68, 38))
                            .stroke(Stroke::new(1.0, theme::LIVE))
                            .corner_radius(CornerRadius::same(10))
                            .inner_margin(egui::Margin::symmetric(8, 2))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0;
                                    icons::status_dot(ui, 3.5, theme::LIVE);
                                    ui.label(
                                        RichText::new(format!("REC {:02}:{:02}", mins, secs))
                                            .monospace()
                                            .strong()
                                            .size(11.5)
                                            .color(Color32::from_rgb(252, 165, 165)),
                                    );
                                });
                            });
                    } else if self.is_capturing() {
                        egui::Frame::new()
                            .fill(Color32::from_rgba_unmultiplied(16, 185, 129, 28))
                            .stroke(Stroke::new(1.0, theme::OK))
                            .corner_radius(CornerRadius::same(10))
                            .inner_margin(egui::Margin::symmetric(8, 2))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0;
                                    icons::status_dot(ui, 3.5, theme::OK);
                                    ui.label(
                                        RichText::new("LIVE PREVIEW")
                                            .monospace()
                                            .strong()
                                            .size(11.0)
                                            .color(theme::OK),
                                    );
                                });
                            });
                    }

                    if let Some(rep) = &self.replay_session {
                        let secs = (rep.stats().elapsed_secs as u32).min(30);
                        egui::Frame::new()
                            .fill(Color32::from_rgba_unmultiplied(245, 158, 11, 28))
                            .stroke(Stroke::new(1.0, theme::WARN))
                            .corner_radius(CornerRadius::same(10))
                            .inner_margin(egui::Margin::symmetric(8, 2))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(format!("CLIP READY · {}s", secs))
                                        .monospace()
                                        .strong()
                                        .size(11.0)
                                        .color(theme::WARN),
                                );
                            });
                    }

                    ui.add_space(4.0);

                    // Primary Monitor quick selector
                    let current_label = self
                        .monitors
                        .get(self.selected_monitor)
                        .map(|m| m.name.as_str())
                        .unwrap_or("No Display");

                    let mut monitor_changed = false;
                    egui::ComboBox::from_id_salt("monitor_picker")
                        .width(164.0)
                        .truncate()
                        .selected_text(current_label)
                        .show_ui(ui, |ui| {
                            for (idx, mon) in self.monitors.iter().enumerate() {
                                if ui
                                    .selectable_value(&mut self.selected_monitor, idx, &mon.name)
                                    .changed()
                                {
                                    monitor_changed = true;
                                }
                            }
                        });
                    if monitor_changed {
                        let new_idx = self.selected_monitor;
                        if let Some(scene) = self.scenes.get_mut(self.active_scene) {
                            for layer in &mut scene.layers {
                                if let LayerKind::DisplayCapture { monitor_index } = &mut layer.kind
                                {
                                    *monitor_index = new_idx;
                                    if let Some(cap) = self.active_captures.remove(&layer.id) {
                                        cap.session.stop();
                                    }
                                }
                            }
                        }
                        self.sync_scene_captures();
                    }

                    if ui.button("Refresh").clicked() {
                        self.refresh_devices();
                        self.toast("Refreshed displays, windows, and audio devices");
                    }

                    // Clean single-screen 16:9 / 9:16 switcher + optional Dual Preview toggle
                    // (Dual view also activates automatically when live-streaming to both 16:9 & TikTok 9:16)
                    ui.add_space(4.0);
                    let eff_mode = self.effective_viewport_mode();
                    let is_dual_active = eff_mode == ViewportMode::Dual;
                    let single_idx = if eff_mode == ViewportMode::VerticalOnly {
                        1
                    } else {
                        0
                    };
                    if let Some(chosen_idx) = widgets::segmented_control(
                        ui,
                        "viewport_mode_seg",
                        Some(IconKind::Monitor),
                        &["16:9", "9:16"],
                        single_idx,
                        self.viewport_mode_spring.value,
                        28.0,
                        42.0,
                    ) {
                        let next = if chosen_idx == 1 {
                            ViewportMode::VerticalOnly
                        } else {
                            ViewportMode::LandscapeOnly
                        };
                        self.set_viewport_mode(next);
                    }

                    ui.add_space(2.0);
                    let dual_preview_on = self.viewport_mode == ViewportMode::Dual;
                    if widgets::top_pill_button(
                        ui,
                        IconKind::Sidebar,
                        "Dual",
                        is_dual_active.then_some(theme::ACCENT),
                    )
                    .on_hover_text(
                        "Preview both Twitch (16:9) & TikTok (9:16) screens side-by-side (also auto-shows when live on TikTok)",
                    )
                    .clicked()
                    {
                        if dual_preview_on {
                            self.set_viewport_mode(ViewportMode::LandscapeOnly);
                        } else {
                            self.set_viewport_mode(ViewportMode::Dual);
                        }
                    }

                    ui.add_space(2.0);
                    let ldim = self.landscape_res.dimensions();
                    let badge_label = match eff_mode {
                        ViewportMode::Dual => format!(
                            "{}/{} · {}p",
                            self.landscape_res.short_label(),
                            self.vertical_res.short_label(),
                            self.output_fps
                        ),
                        ViewportMode::LandscapeOnly => {
                            format!("{}x{} · {} FPS", ldim[0], ldim[1], self.output_fps)
                        }
                        ViewportMode::VerticalOnly => format!(
                            "{} {} FPS",
                            self.vertical_res.short_label(),
                            self.output_fps
                        ),
                    };
                    let out_btn = widgets::top_pill_button(
                        ui,
                        IconKind::Gear,
                        &badge_label,
                        self.show_output_popover.then_some(theme::ACCENT),
                    )
                    .on_hover_text("Customize 16:9 & 9:16 output resolution and frame rate");
                    if out_btn.clicked() {
                        self.output_popover_anchor =
                            Pos2::new(out_btn.rect.left(), out_btn.rect.bottom() + 6.0);
                        self.show_output_popover = !self.show_output_popover;
                        self.output_popover_spring.set_target(
                            if self.show_output_popover { 1.0 } else { 0.0 },
                            self.reduced_motion,
                        );
                    }

                    // 1-Click Fast Connect Channel button (Twitch / TikTok / YouTube / Kick)
                    ui.add_space(2.0);
                    let any_chat_live = matches!(
                        self.chat_manager.twitch_status(),
                        PlatformConnectionState::Connected(_)
                    ) || matches!(
                        self.chat_manager.youtube_status(),
                        PlatformConnectionState::Connected(_)
                    ) || matches!(
                        self.chat_manager.kick_status(),
                        PlatformConnectionState::Connected(_)
                    ) || matches!(
                        self.chat_manager.tiktok_status(),
                        PlatformConnectionState::Connected(_)
                    );
                    let connect_btn = widgets::top_pill_button(
                        ui,
                        IconKind::Globe,
                        "Connect",
                        if self.show_fast_connect_popover {
                            Some(theme::ACCENT)
                        } else if any_chat_live {
                            Some(theme::OK)
                        } else {
                            None
                        },
                    )
                    .on_hover_text(
                        "Fast-connect Twitch, TikTok, YouTube & Kick chat (zero auth code) or jump straight to Stream Key settings",
                    );
                    if connect_btn.clicked() {
                        if self.show_fast_connect_popover {
                            self.close_fast_connect();
                        } else {
                            self.open_fast_connect(
                                FastConnectTab::QuickChat,
                                Some(Pos2::new(
                                    connect_btn.rect.left(),
                                    connect_btn.rect.bottom() + 6.0,
                                )),
                            );
                        }
                    }

                    // 1-Monitor Transparent Click-Through In-Game Chat HUD button
                    ui.add_space(2.0);
                    let hud_btn = widgets::top_pill_button(
                        ui,
                        IconKind::Eye,
                        if self.chat_hud_cfg.enabled {
                            "Chat HUD: On"
                        } else {
                            "Chat HUD"
                        },
                        if self.chat_hud_cfg.enabled {
                            Some(theme::OK)
                        } else if self.show_hud_popover {
                            Some(theme::ACCENT)
                        } else {
                            None
                        },
                    )
                    .on_hover_text(
                        "1-monitor see-through click-through in-game chat overlay (0% game input steal)",
                    );
                    if hud_btn.clicked() {
                        self.hud_popover_anchor =
                            Pos2::new(hud_btn.rect.left(), hud_btn.rect.bottom() + 6.0);
                        self.show_hud_popover = !self.show_hud_popover;
                        if self.show_hud_popover {
                            self.show_output_popover = false;
                            self.output_popover_spring.set_target(0.0, self.reduced_motion);
                            self.show_framing_popover = false;
                            self.framing_popover_spring.set_target(0.0, self.reduced_motion);
                            self.close_fast_connect();
                        }
                        self.hud_popover_spring.set_target(
                            if self.show_hud_popover { 1.0 } else { 0.0 },
                            self.reduced_motion,
                        );
                        if self.show_hud_popover {
                            self.show_privacy_popover = false;
                        }
                    }

                    // Privacy Shield (Game-Only) for Primary Display: hides Discord/Chrome/Desktop on Alt-Tab!
                    ui.add_space(2.0);
                    let priv_lbl = if self.privacy_shield_enabled {
                        "Privacy: On"
                    } else {
                        "Privacy"
                    };
                    let priv_btn = widgets::top_pill_button(
                        ui,
                        IconKind::Lock,
                        priv_lbl,
                        if self.privacy_shield_enabled {
                            Some(theme::OK)
                        } else if self.show_privacy_popover {
                            Some(theme::ACCENT)
                        } else {
                            None
                        },
                    )
                    .on_hover_text(
                        "Privacy Shield (Game-Only): stream Primary Display at max FPS while automatically hiding Discord, Chrome, and desktop tabs when you Alt-Tab out of your game",
                    );
                    if priv_btn.clicked() {
                        self.privacy_popover_anchor =
                            Pos2::new(priv_btn.rect.left(), priv_btn.rect.bottom() + 6.0);
                        self.show_privacy_popover = !self.show_privacy_popover;
                        if self.show_privacy_popover {
                            self.show_hud_popover = false;
                            self.hud_popover_spring.set_target(0.0, self.reduced_motion);
                            self.show_output_popover = false;
                            self.output_popover_spring.set_target(0.0, self.reduced_motion);
                            self.show_framing_popover = false;
                            self.framing_popover_spring.set_target(0.0, self.reduced_motion);
                            self.close_fast_connect();
                            self.windows = list_windows().unwrap_or_default();
                        }
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // Creator Rail toggle
                        if widgets::top_pill_button(
                            ui,
                            IconKind::Sidebar,
                            "Chat Rail",
                            self.show_creator_rail.then_some(theme::ACCENT),
                        )
                        .clicked()
                        {
                            self.show_creator_rail = !self.show_creator_rail;
                        }

                        // Gaming Mode toggle (0% UI GPU steal)
                        let gm_label = if self.gaming_mode {
                            "Game Mode: On"
                        } else {
                            "Game Mode"
                        };
                        if widgets::top_pill_button(
                            ui,
                            if self.gaming_mode {
                                IconKind::EyeOff
                            } else {
                                IconKind::Eye
                            },
                            gm_label,
                            self.gaming_mode.then_some(theme::OK),
                        )
                        .on_hover_text("Pause UI preview & GPU compositing for 0% GPU impact while gaming")
                        .clicked()
                        {
                            self.set_gaming_mode(!self.gaming_mode);
                        }

                        // Telemetry strip
                        let dropped = self.total_dropped();
                        egui::Frame::new()
                            .fill(theme::ELEVATED)
                            .stroke(Stroke::new(1.0, theme::LINE))
                            .corner_radius(CornerRadius::same(5))
                            .inner_margin(egui::Margin::symmetric(10, 4))
                            .show(ui, |ui| {
                                ui.with_layout(
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(format!("{:5.1} FPS", self.metrics.fps()))
                                                .monospace()
                                                .size(12.0)
                                                .color(if self.is_capturing() {
                                                    theme::OK
                                                } else {
                                                    theme::MUTED
                                                }),
                                        );
                                        ui.label(RichText::new("|").color(theme::LINE));
                                        ui.label(
                                            RichText::new(format!(
                                                "{:4.1} ms",
                                                self.metrics.avg_latency_ms()
                                            ))
                                            .monospace()
                                            .size(12.0)
                                            .color(theme::INK),
                                        );
                                        ui.label(RichText::new("|").color(theme::LINE));
                                        ui.label(
                                            RichText::new(format!("DROP {}", dropped))
                                                .monospace()
                                                .size(12.0)
                                                .color(if dropped == 0 {
                                                    theme::MUTED
                                                } else {
                                                    theme::WARN
                                                }),
                                        );
                                    },
                                );
                            });
                    });
                });
            });
    }

    fn draw_status_bar(&self, ui: &mut egui::Ui) {
        egui::Panel::bottom("status_bar")
            .frame(
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .stroke(Stroke::new(1.0, theme::LINE))
                    .inner_margin(egui::Margin::symmetric(12, 5)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let dot_color = if self.test_stream_active {
                        theme::WARN
                    } else if self.is_streaming() || self.recording_session.is_some() {
                        theme::LIVE
                    } else if self.is_capturing() {
                        theme::OK
                    } else {
                        theme::MUTED
                    };
                    icons::status_dot(ui, 3.5, dot_color);
                    let status = if self.is_streaming() {
                        let mut secs_total = 0u32;
                        let mut summary: Vec<String> = Vec::new();
                        let mut enc_name = self.hw_encoder_name.clone();
                        for (tag, sess) in [
                            ("16:9", self.stream_session_landscape.as_ref()),
                            ("9:16", self.stream_session_vertical.as_ref()),
                        ] {
                            if let Some(s) = sess {
                                let st = s.stats();
                                secs_total = secs_total.max(st.elapsed_secs as u32);
                                enc_name = st.encoder_name;
                                for t in st.targets {
                                    let entry = if self.test_stream_active {
                                        format!(
                                            "Private (No VOD) {:.0}k · {} frames",
                                            t.bitrate_kbps, t.video_frames_sent
                                        )
                                    } else {
                                        match &t.state {
                                            TargetState::Live => format!(
                                                "{}({}) Live {:.0}k",
                                                t.platform.short_code(),
                                                tag,
                                                t.bitrate_kbps
                                            ),
                                            TargetState::BufferingDelay {
                                                remaining_secs,
                                                total_secs: _,
                                            } => format!(
                                                "{}({}) Delay {}s",
                                                t.platform.short_code(),
                                                tag,
                                                remaining_secs
                                            ),
                                            TargetState::Connecting => {
                                                format!("{}({}) Connecting", t.platform.short_code(), tag)
                                            }
                                            TargetState::Reconnecting(_) => {
                                                format!("{}({}) Retrying", t.platform.short_code(), tag)
                                            }
                                            TargetState::Error(_) => {
                                                format!("{}({}) Error", t.platform.short_code(), tag)
                                            }
                                            TargetState::Idle => {
                                                format!("{}({}) Idle", t.platform.short_code(), tag)
                                            }
                                        }
                                    };
                                    summary.push(entry);
                                }
                            }
                        }
                        let mins = secs_total / 60;
                        let secs = secs_total % 60;
                        let prefix = if self.test_stream_active {
                            "TEST STREAM"
                        } else {
                            "LIVE"
                        };
                        format!(
                            "{} {:02}:{:02} · {} · {}",
                            prefix,
                            mins,
                            secs,
                            summary.join(" | "),
                            enc_name
                        )
                    } else if let Some(rec) = &self.recording_session {
                        let st = rec.stats();
                        let mins = (st.elapsed_secs as u32) / 60;
                        let secs = (st.elapsed_secs as u32) % 60;
                        format!(
                            "REC {:02}:{:02} · {} ({:.1} ms/frame · drop {})",
                            mins, secs, self.hw_encoder_name, st.avg_encode_ms, st.dropped_frames
                        )
                    } else if self.replay_session.is_some() {
                        format!("SAVE LAST 30S READY · {}", self.hw_encoder_name)
                    } else if self.is_capturing() && self.gaming_mode {
                        format!("CAPTURE ACTIVE · GAMING MODE · {}", self.hw_encoder_name)
                    } else if self.is_capturing() {
                        format!("GPU COMPOSITOR ACTIVE · {}", self.hw_encoder_name)
                    } else {
                        format!("IDLE · HW ENCODER: {}", self.hw_encoder_name)
                    };
                    ui.label(RichText::new(status).monospace().size(11.5).color(theme::MUTED));

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let ldim = self.landscape_res.dimensions();
                        let vdim = self.vertical_res.dimensions();
                        let res_text = match self.effective_viewport_mode() {
                            ViewportMode::Dual => format!(
                                "RAM {:.0} MB · 16:9 {}x{} + 9:16 {}x{} @ {}fps · Native Rust wgpu",
                                self.ram_mb, ldim[0], ldim[1], vdim[0], vdim[1], self.output_fps
                            ),
                            ViewportMode::LandscapeOnly => format!(
                                "RAM {:.0} MB · 16:9 {}x{} @ {}fps · Native Rust wgpu",
                                self.ram_mb, ldim[0], ldim[1], self.output_fps
                            ),
                            ViewportMode::VerticalOnly => format!(
                                "RAM {:.0} MB · 9:16 {}x{} @ {}fps · Native Rust wgpu",
                                self.ram_mb, vdim[0], vdim[1], self.output_fps
                            ),
                        };
                        ui.label(
                            RichText::new(res_text)
                                .monospace()
                                .size(11.5)
                                .color(theme::MUTED),
                        );
                    });
                });
            });
    }

    fn draw_creator_rail(&mut self, ui: &mut egui::Ui) {
        if !self.show_creator_rail {
            return;
        }

        egui::Panel::right("creator_rail")
            .resizable(true)
            .default_size(290.0)
            .size_range(240.0..=420.0)
            .frame(
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .stroke(Stroke::new(1.0, theme::LINE))
                    .inner_margin(egui::Margin::same(10)),
            )
            .show(ui, |ui| {
                ui.set_clip_rect(ui.max_rect());
                let rail_w = ui.available_width();
                ui.set_max_width(rail_w);

                // Activity Feed
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("ACTIVITY FEED")
                            .strong()
                            .size(11.5)
                            .color(theme::MUTED),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Test Alert").clicked() {
                            self.alert_until = Some(Instant::now() + Duration::from_secs(3));
                            self.push_activity(UnifiedActivityEvent {
                                platform: ChatPlatform::Twitch,
                                kind: ActivityKind::GiftSub,
                                user: "TestViewer".to_owned(),
                                action: "gifted 5 Tier 1 Subs!".to_owned(),
                                age: "now".to_owned(),
                            });
                        }
                    });
                });
                ui.separator();

                let card_inner_w = (rail_w - 16.0).max(120.0);
                for ev in self.activities.iter().take(4) {
                    egui::Frame::new()
                        .fill(theme::ELEVATED)
                        .corner_radius(CornerRadius::same(5))
                        .inner_margin(egui::Margin::symmetric(8, 5))
                        .show(ui, |ui| {
                            ui.set_width(card_inner_w);
                            ui.set_max_width(card_inner_w);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.0;
                                icons::draw_chat_platform_logo(ui, ev.platform, 15.0);
                                if ev.kind != ActivityKind::System {
                                    icons::draw_activity_kind_icon(ui, ev.kind, 15.0);
                                }
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&ev.user)
                                            .strong()
                                            .size(11.5)
                                            .color(theme::INK),
                                    )
                                    .truncate(),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(&ev.age)
                                                .monospace()
                                                .size(10.0)
                                                .color(theme::MUTED),
                                        );
                                    },
                                );
                            });
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&ev.action)
                                        .size(11.0)
                                        .color(theme::MUTED),
                                )
                                .wrap(),
                            );
                        });
                }

                ui.add_space(10.0);

                // Unified Live Chat Header (Twitch + TikTok + YouTube + Kick logos & status dots + Link button)
                let state_color = |s: &PlatformConnectionState| match s {
                    PlatformConnectionState::Connected(_) => theme::OK,
                    PlatformConnectionState::Connecting => theme::WARN,
                    PlatformConnectionState::Error(_) => theme::LIVE,
                    PlatformConnectionState::Disconnected => theme::MUTED,
                };
                let tw_col = state_color(&self.chat_manager.twitch_status());
                let tt_col = state_color(&self.chat_manager.tiktok_status());
                let yt_col = state_color(&self.chat_manager.youtube_status());
                let kk_col = state_color(&self.chat_manager.kick_status());

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("LIVE CHAT")
                            .strong()
                            .size(11.5)
                            .color(theme::MUTED),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 3.0;
                        let link_btn = ui
                            .small_button("Link")
                            .on_hover_text(
                                "Fast-connect Twitch, TikTok, YouTube, or Kick live chat",
                            );
                        if link_btn.clicked() {
                            self.open_fast_connect(
                                FastConnectTab::QuickChat,
                                Some(Pos2::new(
                                    (link_btn.rect.left() - 360.0).max(16.0),
                                    link_btn.rect.bottom() + 6.0,
                                )),
                            );
                        }
                        icons::draw_chat_platform_logo(ui, ChatPlatform::Kick, 13.0);
                        icons::status_dot(ui, 2.5, kk_col);
                        icons::draw_chat_platform_logo(ui, ChatPlatform::YouTube, 13.0);
                        icons::status_dot(ui, 2.5, yt_col);
                        icons::draw_chat_platform_logo(ui, ChatPlatform::TikTok, 13.0);
                        icons::status_dot(ui, 2.5, tt_col);
                        icons::draw_chat_platform_logo(ui, ChatPlatform::Twitch, 13.0);
                        icons::status_dot(ui, 2.5, tw_col);
                    });
                });

                // Platform filter pills: All | TW | TT | YT | Kick
                ui.add_space(3.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    if widgets::filter_pill(ui, "All", self.chat_filter.is_none(), theme::ACCENT)
                        .clicked()
                    {
                        self.chat_filter = None;
                    }
                    if widgets::filter_pill(
                        ui,
                        "TW",
                        self.chat_filter == Some(ChatPlatform::Twitch),
                        theme::TWITCH,
                    )
                    .clicked()
                    {
                        self.chat_filter = Some(ChatPlatform::Twitch);
                    }
                    if widgets::filter_pill(
                        ui,
                        "TT",
                        self.chat_filter == Some(ChatPlatform::TikTok),
                        theme::TIKTOK,
                    )
                    .clicked()
                    {
                        self.chat_filter = Some(ChatPlatform::TikTok);
                    }
                    if widgets::filter_pill(
                        ui,
                        "YT",
                        self.chat_filter == Some(ChatPlatform::YouTube),
                        theme::YOUTUBE,
                    )
                    .clicked()
                    {
                        self.chat_filter = Some(ChatPlatform::YouTube);
                    }
                    if widgets::filter_pill(
                        ui,
                        "Kick",
                        self.chat_filter == Some(ChatPlatform::Kick),
                        theme::KICK,
                    )
                    .clicked()
                    {
                        self.chat_filter = Some(ChatPlatform::Kick);
                    }
                });
                ui.separator();

                let input_height = 36.0;
                let scroll_height = (ui.available_height() - input_height - 16.0).max(120.0);
                let chat_inner_w = (rail_w - 18.0).max(120.0);

                egui::Frame::new()
                    .fill(theme::BG_DEEP)
                    .stroke(Stroke::new(1.0, theme::LINE))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_width(chat_inner_w);
                        ui.set_max_width(chat_inner_w);
                        ui.set_min_height(scroll_height);
                        egui::ScrollArea::vertical()
                            .id_salt("live_chat_scroll")
                            .auto_shrink([false, false])
                            .min_scrolled_height(scroll_height)
                            .max_height(scroll_height)
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                let content_w = (chat_inner_w - 12.0).max(100.0);
                                ui.set_width(content_w);
                                ui.set_max_width(content_w);
                                for msg in &self.chat_messages {
                                    if let Some(filter) = self.chat_filter
                                        && msg.platform != filter
                                    {
                                        continue;
                                    }
                                    ui.horizontal_wrapped(|ui| {
                                        ui.set_max_width(content_w);
                                        ui.spacing_mut().item_spacing.x = 4.0;
                                        icons::draw_chat_platform_logo(ui, msg.platform, 15.0);
                                        for &badge in &msg.badges {
                                            icons::draw_chat_badge_icon(ui, badge, 15.0);
                                        }
                                        let author_col = Color32::from_rgb(
                                            msg.author_rgb[0],
                                            msg.author_rgb[1],
                                            msg.author_rgb[2],
                                        );
                                        ui.label(
                                            RichText::new(format!("{}:", msg.author))
                                                .strong()
                                                .size(12.0)
                                                .color(author_col),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&msg.body)
                                                    .size(12.0)
                                                    .color(theme::INK),
                                            )
                                            .wrap(),
                                        );
                                    });
                                    ui.add_space(4.0);
                                }
                            });
                    });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let hint = if self.chat_manager.can_send_twitch() {
                        "Send to Twitch chat..."
                    } else {
                        "Send local preview message..."
                    };
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.chat_draft)
                            .hint_text(hint)
                            .desired_width((ui.available_width() - 62.0).max(60.0)),
                    );
                    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if (ui.button("Send").clicked() || enter) && !self.chat_draft.trim().is_empty()
                    {
                        let body = self.chat_draft.trim().to_owned();
                        if self.chat_manager.can_send_twitch() {
                            if let Err(err) = self.chat_manager.send_twitch_message(&body) {
                                self.toast(err.to_string());
                            } else {
                                self.push_chat_message(UnifiedChatMessage {
                                    platform: ChatPlatform::Twitch,
                                    author: if self.twitch_username_draft.trim().is_empty() {
                                        "You".to_owned()
                                    } else {
                                        self.twitch_username_draft.trim().to_owned()
                                    },
                                    author_rgb: [16, 185, 129],
                                    badges: vec![ChatBadge::Broadcaster],
                                    body,
                                });
                            }
                        } else {
                            self.push_chat_message(UnifiedChatMessage {
                                platform: ChatPlatform::System,
                                author: "You".to_owned(),
                                author_rgb: [16, 185, 129],
                                badges: Vec::new(),
                                body,
                            });
                        }
                        self.chat_draft.clear();
                    }
                });
            });
    }

    fn draw_obs_bottom_docks(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("obs_docks")
            .resizable(true)
            .default_size(258.0)
            .size_range(215.0..=350.0)
            .frame(
                egui::Frame::new()
                    .fill(theme::BG_DEEP)
                    .inner_margin(egui::Margin::same(8)),
            )
            .show(ui, |ui| {
                // Draw a crisp 1px top divider strictly bounded to obs_docks (never crossing into Live Chat!)
                let outer_rect = ui.max_rect().expand(8.0);
                ui.painter().hline(
                    outer_rect.left()..=outer_rect.right(),
                    outer_rect.top() + 0.5,
                    Stroke::new(1.0, theme::LINE),
                );

                let bounds = ui.available_rect_before_wrap();
                ui.set_clip_rect(bounds);
                let avail_w = bounds.width().max(0.0);
                let avail_h = bounds.height().max(0.0);
                let gap = 8.0;
                let [w_scenes, w_sources, w_audio, w_controls] =
                    layout::compute_dock_widths(avail_w, gap);

                let y0 = bounds.top();
                let x0 = bounds.left();
                let x1 = x0 + w_scenes + gap;
                let x2 = x1 + w_sources + gap;
                let x3 = x2 + w_audio + gap;
                let r_scenes = Rect::from_min_size(Pos2::new(x0, y0), egui::vec2(w_scenes, avail_h));
                let r_sources =
                    Rect::from_min_size(Pos2::new(x1, y0), egui::vec2(w_sources, avail_h));
                let r_audio = Rect::from_min_size(Pos2::new(x2, y0), egui::vec2(w_audio, avail_h));
                let r_controls = Rect::from_min_max(
                    Pos2::new(x3, y0),
                    Pos2::new((x3 + w_controls).min(bounds.right()), bounds.bottom()),
                );
                // Reserve full dock area cleanly in parent layout
                let _ = ui.allocate_exact_size(egui::vec2(avail_w, avail_h), egui::Sense::hover());

                // Dock 1: Scenes (OBS style)
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(r_scenes)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                    |ui| {
                        ui.set_clip_rect(r_scenes);
                        theme::dock_frame().show(ui, |ui| {
                            let inner_w = (r_scenes.width() - 22.0).max(40.0);
                            let inner_h = (r_scenes.height() - 22.0).max(100.0);
                            ui.set_min_size(egui::vec2(inner_w, inner_h));
                            ui.set_max_width(inner_w);

                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("SCENES")
                                            .strong()
                                            .size(11.0)
                                            .color(theme::MUTED),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if widgets::icon_button(
                                                ui,
                                                IconKind::Minus,
                                                "Remove Scene",
                                            )
                                            .clicked()
                                                && self.scenes.len() > 1
                                            {
                                                self.scenes.remove(self.active_scene);
                                                if self.active_scene >= self.scenes.len() {
                                                    self.active_scene = self.scenes.len() - 1;
                                                }
                                                self.selected_layer_id = None;
                                                self.sync_scene_captures();
                                            }
                                            if widgets::icon_button(ui, IconKind::Plus, "Add Scene")
                                                .clicked()
                                            {
                                                let id = self.alloc_id();
                                                let n = self.scenes.len() + 1;
                                                self.scenes.push(Scene {
                                                    id,
                                                    name: format!("Scene {}", n),
                                                    layers: Vec::new(),
                                                });
                                            }
                                        },
                                    );
                                });
                                ui.separator();
                                ui.spacing_mut().item_spacing.y = 4.0;

                                let mut switch_to = None;
                                egui::ScrollArea::vertical()
                                    .id_salt("scenes_scroll")
                                    .max_height((inner_h - 30.0).max(80.0))
                                    .show(ui, |ui| {
                                        for (idx, scene) in self.scenes.iter().enumerate() {
                                            let hotkey = format!("F{}", idx + 1);
                                            let selected = idx == self.active_scene;
                                            if widgets::scene_row(ui, &scene.name, &hotkey, selected)
                                                .clicked()
                                            {
                                                switch_to = Some(idx);
                                            }
                                        }
                                    });
                                if let Some(idx) = switch_to
                                    && idx != self.active_scene
                                {
                                    self.active_scene = idx;
                                    self.selected_layer_id = self
                                        .scenes
                                        .get(idx)
                                        .and_then(|s| s.layers.last().map(|l| l.id));
                                    self.sync_scene_captures();
                                }
                            });
                        },
                    );

                // Dock 2: Sources (Real multi-layer GPU sources for the active scene!)
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(r_sources)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                    |ui| {
                        ui.set_clip_rect(r_sources);
                        theme::dock_frame().show(ui, |ui| {
                            let inner_w = (r_sources.width() - 22.0).max(40.0);
                            let inner_h = (r_sources.height() - 22.0).max(100.0);
                            ui.set_min_size(egui::vec2(inner_w, inner_h));
                            ui.set_max_width(inner_w);

                                let mut remove_selected = false;
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("SOURCES")
                                            .strong()
                                            .size(11.0)
                                            .color(theme::MUTED),
                                    );
                                    let active_tag_col = theme::INK;
                                    ui.label(
                                        RichText::new(self.active_canvas.short_label())
                                            .monospace()
                                            .strong()
                                            .size(10.0)
                                            .color(active_tag_col),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if widgets::icon_button(
                                                ui,
                                                IconKind::Minus,
                                                "Remove Selected Source",
                                            )
                                            .clicked()
                                            {
                                                remove_selected = true;
                                            }
                                            let add_btn = widgets::icon_button(
                                                ui,
                                                IconKind::Plus,
                                                "Add Source (Display, Game Window, Web Overlay, Image)",
                                            );
                                            if self.add_source_return_focus {
                                                add_btn.request_focus();
                                                self.add_source_return_focus = false;
                                            }
                                            if add_btn.clicked() {
                                                self.open_add_source_modal();
                                            }
                                        },
                                    );
                                });
                                ui.separator();

                                let mut needs_sync = false;
                                if remove_selected
                                    && let Some(sel_id) = self.selected_layer_id
                                    && let Some(scene) = self.scenes.get_mut(self.active_scene)
                                {
                                    scene.layers.retain(|l| l.id != sel_id);
                                    if let Some(comp) = &mut self.compositor {
                                        comp.remove_layer_texture(sel_id);
                                    }
                                    self.overlay_pixel_cache.remove(&sel_id);
                                    if let Some(s) = &self.stream_session_landscape {
                                        s.remove_gpu_overlay(sel_id);
                                    }
                                    if let Some(s) = &self.stream_session_vertical {
                                        s.remove_gpu_overlay(sel_id);
                                    }
                                    self.selected_layer_id = scene.layers.last().map(|l| l.id);
                                    needs_sync = true;
                                }

                                let scroll_h = (inner_h - 30.0).max(80.0);
                                egui::ScrollArea::vertical()
                                    .id_salt("sources_scroll")
                                    .max_height(scroll_h)
                                    .show(ui, |ui| {
                                        ui.spacing_mut().item_spacing.y = 4.0;
                                        if let Some(scene) = self.scenes.get_mut(self.active_scene)
                                        {
                                            // Display top-to-bottom (frontmost layer first, like OBS)
                                            for layer in scene.layers.iter_mut().rev() {
                                                let icon = match layer.kind {
                                                    LayerKind::DisplayCapture { .. } => {
                                                        IconKind::Monitor
                                                    }
                                                    LayerKind::WindowCapture { .. } => {
                                                        IconKind::Camera
                                                    }
                                                    LayerKind::ImageOverlay { .. } => {
                                                        IconKind::Image
                                                    }
                                                    LayerKind::WebOverlay { .. } => {
                                                        IconKind::Globe
                                                    }
                                                    LayerKind::SolidColor { .. } => IconKind::Bolt,
                                                };
                                                let active_canvas = self.active_canvas;
                                                let was_visible = layer.visible_for(active_canvas);
                                                let mut vis = was_visible;
                                                let is_selected =
                                                    self.selected_layer_id == Some(layer.id);
                                                let resp = widgets::source_row(
                                                    ui,
                                                    icon,
                                                    &layer.name,
                                                    is_selected,
                                                    &mut vis,
                                                    &mut layer.locked,
                                                );
                                                if resp.clicked() {
                                                    self.selected_layer_id = Some(layer.id);
                                                }
                                                if vis != was_visible {
                                                    *layer.visible_mut_for(active_canvas) = vis;
                                                    self.canvas_dirty = true;
                                                    needs_sync = true;
                                                }
                                            }
                                            if scene.layers.is_empty() {
                                                ui.label(
                                                    RichText::new("No sources — click + to add")
                                                        .size(12.0)
                                                        .color(theme::MUTED),
                                                );
                                            }
                                        }
                                    });

                                if needs_sync {
                                    self.sync_scene_captures();
                                }
                            });
                        },
                    );

                // Dock 3: Live WASAPI Audio Mixer
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(r_audio)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                    |ui| {
                        ui.set_clip_rect(r_audio);
                        theme::dock_frame().show(ui, |ui| {
                            let inner_w = (r_audio.width() - 22.0).max(40.0);
                            let inner_h = (r_audio.height() - 22.0).max(100.0);
                            ui.set_min_size(egui::vec2(inner_w, inner_h));
                            ui.set_max_width(inner_w);

                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("AUDIO MIXER")
                                            .strong()
                                            .size(11.0)
                                            .color(theme::MUTED),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .small_button("+ Audio")
                                                .on_hover_text(
                                                    "Add another desktop/output audio track",
                                                )
                                                .clicked()
                                            {
                                                let count = self
                                                    .audio_tracks
                                                    .iter()
                                                    .filter(|t| {
                                                        t.kind == AudioDeviceKind::OutputLoopback
                                                    })
                                                    .count()
                                                    + 1;
                                                let id = self.next_track_id;
                                                self.next_track_id += 1;
                                                let track = AudioTrackUi {
                                                    id,
                                                    label: format!("Audio Output {}", count),
                                                    kind: AudioDeviceKind::OutputLoopback,
                                                    selected_device_id: None,
                                                    volume: 0.85,
                                                    muted: false,
                                                    noise_gate: false,
                                                    smoothed_meter: 0.0,
                                                };
                                                if let Some(mixer) = &self.audio_mixer {
                                                    mixer.add_track(
                                                        track.id,
                                                        track.kind,
                                                        None,
                                                        track.volume,
                                                        track.noise_gate,
                                                    );
                                                }
                                                self.audio_tracks.push(track);
                                            }
                                            if ui
                                                .small_button("+ Mic")
                                                .on_hover_text("Add another microphone input track")
                                                .clicked()
                                            {
                                                let count = self
                                                    .audio_tracks
                                                    .iter()
                                                    .filter(|t| t.kind == AudioDeviceKind::InputMic)
                                                    .count()
                                                    + 1;
                                                let id = self.next_track_id;
                                                self.next_track_id += 1;
                                                let track = AudioTrackUi {
                                                    id,
                                                    label: format!("Microphone {}", count),
                                                    kind: AudioDeviceKind::InputMic,
                                                    selected_device_id: None,
                                                    volume: 0.90,
                                                    muted: false,
                                                    noise_gate: true,
                                                    smoothed_meter: 0.0,
                                                };
                                                if let Some(mixer) = &self.audio_mixer {
                                                    mixer.add_track(
                                                        track.id,
                                                        track.kind,
                                                        None,
                                                        track.volume,
                                                        track.noise_gate,
                                                    );
                                                }
                                                self.audio_tracks.push(track);
                                            }
                                        },
                                    );
                                });
                                ui.separator();

                                // Real-time Master Bus Output VU meter (combined mix)
                                widgets::master_meter_bar(ui, self.master_meter);
                                ui.add_space(4.0);

                                let mut remove_idx: Option<usize> = None;
                                let scroll_h = (inner_h - 48.0).max(80.0);
                                egui::ScrollArea::vertical()
                                    .id_salt("audio_mixer_scroll")
                                    .max_height(scroll_h)
                                    .show(ui, |ui| {
                                        ui.spacing_mut().item_spacing.y = 4.0;
                                        let can_remove_any = self.audio_tracks.len() > 1;

                                        for (idx, track) in self.audio_tracks.iter_mut().enumerate()
                                        {
                                            let icon = match track.kind {
                                                AudioDeviceKind::OutputLoopback => {
                                                    IconKind::Speaker
                                                }
                                                AudioDeviceKind::InputMic => IconKind::Mic,
                                            };

                                            let prev_vol = track.volume;
                                            let prev_muted = track.muted;

                                            if widgets::audio_channel_controls(
                                                ui,
                                                icon,
                                                &track.label,
                                                &mut track.volume,
                                                &mut track.muted,
                                                track.smoothed_meter,
                                                can_remove_any && idx >= 2,
                                            ) {
                                                remove_idx = Some(idx);
                                            }

                                            if let Some(mixer) = &self.audio_mixer {
                                                if (track.volume - prev_vol).abs() > 1e-4 {
                                                    mixer.set_track_volume(track.id, track.volume);
                                                }
                                                if track.muted != prev_muted {
                                                    mixer.set_track_muted(track.id, track.muted);
                                                }
                                            }

                                            let devices = match track.kind {
                                                AudioDeviceKind::OutputLoopback => {
                                                    &self.output_devices
                                                }
                                                AudioDeviceKind::InputMic => &self.input_devices,
                                            };
                                            let selected_label = match &track.selected_device_id {
                                                None => "System Default".to_owned(),
                                                Some(id) => devices
                                                    .iter()
                                                    .find(|d| &d.id == id)
                                                    .map(|d| d.name.clone())
                                                    .unwrap_or_else(|| {
                                                        "Selected Device".to_owned()
                                                    }),
                                            };

                                            let mut changed = false;
                                            let is_mic = track.kind == AudioDeviceKind::InputMic;
                                            let max_chars = if is_mic { 22 } else { 30 };
                                            let short_label: String =
                                                if selected_label.chars().count() > max_chars {
                                                    let mut s: String = selected_label
                                                        .chars()
                                                        .take(max_chars.saturating_sub(3))
                                                        .collect();
                                                    s.push_str("...");
                                                    s
                                                } else {
                                                    selected_label
                                                };
                                            ui.horizontal(|ui| {
                                                let combo_w = if is_mic {
                                                    (inner_w - 58.0).max(80.0)
                                                } else {
                                                    (inner_w - 6.0).max(100.0)
                                                };
                                                egui::ComboBox::from_id_salt(("audio_dev", track.id))
                                                    .width(combo_w)
                                                    .truncate()
                                                    .selected_text(
                                                        RichText::new(short_label)
                                                            .size(11.0)
                                                            .color(theme::MUTED),
                                                    )
                                                    .show_ui(ui, |ui| {
                                                        if ui
                                                            .selectable_value(
                                                                &mut track.selected_device_id,
                                                                None,
                                                                "System Default",
                                                            )
                                                            .changed()
                                                        {
                                                            changed = true;
                                                        }
                                                        for dev in devices {
                                                            if ui
                                                                .selectable_value(
                                                                    &mut track.selected_device_id,
                                                                    Some(dev.id.clone()),
                                                                    &dev.name,
                                                                )
                                                                .changed()
                                                            {
                                                                changed = true;
                                                            }
                                                        }
                                                    });

                                                if is_mic {
                                                    let gate_btn = egui::Button::new(
                                                        RichText::new("Gate")
                                                            .size(10.5)
                                                            .color(if track.noise_gate {
                                                                theme::OK
                                                            } else {
                                                                theme::MUTED
                                                            }),
                                                    )
                                                    .stroke(Stroke::new(
                                                        1.0,
                                                        if track.noise_gate {
                                                            theme::OK
                                                        } else {
                                                            theme::LINE
                                                        },
                                                    ));
                                                    if ui
                                                        .add(gate_btn)
                                                        .on_hover_text("Noise Gate (-38 dB): silences background fan & keyboard noise")
                                                        .clicked()
                                                    {
                                                        track.noise_gate = !track.noise_gate;
                                                        if let Some(mixer) = &self.audio_mixer {
                                                            mixer.set_track_noise_gate(
                                                                track.id,
                                                                track.noise_gate,
                                                            );
                                                        }
                                                    }
                                                }
                                            });
                                            if changed && let Some(mixer) = &self.audio_mixer {
                                                mixer.add_track(
                                                    track.id,
                                                    track.kind,
                                                    track.selected_device_id.clone(),
                                                    track.volume,
                                                    track.noise_gate,
                                                );
                                                if track.muted {
                                                    mixer.set_track_muted(track.id, true);
                                                }
                                            }
                                            ui.add_space(4.0);
                                        }
                                    });

                                if let Some(idx) = remove_idx {
                                    let removed = self.audio_tracks.remove(idx);
                                    if let Some(mixer) = &self.audio_mixer {
                                        mixer.remove_track(removed.id);
                                    }
                                }
                            });
                        },
                    );

                // Dock 4: Controls
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(r_controls)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                    |ui| {
                        ui.set_clip_rect(r_controls);
                        theme::dock_frame().show(ui, |ui| {
                            let inner_w = (r_controls.width() - 22.0).max(40.0);
                            let inner_h = (r_controls.height() - 22.0).max(100.0);
                            ui.set_min_size(egui::vec2(inner_w, inner_h));
                            ui.set_max_width(inner_w);

                                ui.label(
                                    RichText::new("CONTROLS")
                                        .strong()
                                        .size(11.0)
                                        .color(theme::MUTED),
                                );
                                ui.separator();
                                ui.spacing_mut().item_spacing.y = 4.0;

                                // 1. Multi-Stream RTMP/RTMPS (Start Stream / Private Test Stream / Stop)
                                let is_streaming = self.is_streaming();
                                if is_streaming {
                                    let mut secs_total = 0u32;
                                    for sess in [
                                        self.stream_session_landscape.as_ref(),
                                        self.stream_session_vertical.as_ref(),
                                    ]
                                    .into_iter()
                                    .flatten()
                                    {
                                        secs_total =
                                            secs_total.max(sess.stats().elapsed_secs as u32);
                                    }
                                    let stop_label = if self.test_stream_active {
                                        format!(
                                            "Stop Test Stream · {:02}:{:02}",
                                            secs_total / 60,
                                            secs_total % 60
                                        )
                                    } else {
                                        format!(
                                            "End Stream · {:02}:{:02}",
                                            secs_total / 60,
                                            secs_total % 60
                                        )
                                    };
                                    if widgets::studio_button(
                                        ui,
                                        &stop_label,
                                        None,
                                        StudioButtonStyle::Danger,
                                        25.0,
                                    )
                                    .clicked()
                                    {
                                        self.stop_stream();
                                    }
                                } else {
                                    let mut open_go_live = false;
                                    let mut run_private_test = false;
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 5.0;
                                        let test_w = 60.0;
                                        let go_w = (ui.available_width() - test_w - 5.0).max(90.0);
                                        ui.allocate_ui(egui::vec2(go_w, 25.0), |ui| {
                                            if widgets::studio_button(
                                                ui,
                                                "Start Stream",
                                                None,
                                                StudioButtonStyle::Primary,
                                                25.0,
                                            )
                                            .clicked()
                                            {
                                                open_go_live = true;
                                            }
                                        });
                                        ui.allocate_ui(egui::vec2(test_w, 25.0), |ui| {
                                            if widgets::studio_button(
                                                ui,
                                                "Test",
                                                None,
                                                StudioButtonStyle::Subtle,
                                                25.0,
                                            )
                                            .on_hover_text(
                                                "Private Test Stream: runs full GPU-Direct NVENC + audio load to test game FPS & input delay without going public or creating VODs",
                                            )
                                            .clicked()
                                            {
                                                run_private_test = true;
                                            }
                                        });
                                    });
                                    if open_go_live {
                                        self.open_go_live_modal();
                                    } else if run_private_test {
                                        self.start_test_stream();
                                    }
                                }

                                // 2. Hardware Local Recording
                                let is_recording = self.recording_session.is_some();
                                let rec_label = if let Some(rec) = &self.recording_session {
                                    let secs_total = rec.stats().elapsed_secs as u32;
                                    format!(
                                        "Stop Recording · {:02}:{:02}",
                                        secs_total / 60,
                                        secs_total % 60
                                    )
                                } else {
                                    "Start Recording".to_owned()
                                };
                                if widgets::studio_button(
                                    ui,
                                    &rec_label,
                                    None,
                                    if is_recording {
                                        StudioButtonStyle::Danger
                                    } else {
                                        StudioButtonStyle::Subtle
                                    },
                                    24.0,
                                )
                                .clicked()
                                {
                                    if is_recording {
                                        self.stop_recording();
                                    } else {
                                        self.start_recording();
                                    }
                                }

                                // 3. Save Last 30s Instant Clip
                                if let Some(rep) = &self.replay_session {
                                    let secs = (rep.stats().elapsed_secs as u32).min(30);
                                    let mut do_save = false;
                                    let mut do_off = false;
                                    ui.horizontal(|ui| {
                                        let save_w = (ui.available_width() - 36.0).max(80.0);
                                        ui.allocate_ui(egui::vec2(save_w, 24.0), |ui| {
                                            if widgets::studio_button(
                                                ui,
                                                &format!("Save Last 30s ({}s)", secs),
                                                None,
                                                StudioButtonStyle::ActiveWarn,
                                                24.0,
                                            )
                                            .clicked()
                                            {
                                                do_save = true;
                                            }
                                        });
                                        if widgets::studio_button(
                                            ui,
                                            "Off",
                                            None,
                                            StudioButtonStyle::Subtle,
                                            24.0,
                                        )
                                        .clicked()
                                        {
                                            do_off = true;
                                        }
                                    });
                                    if do_save {
                                        self.save_replay_clip();
                                    } else if do_off {
                                        self.stop_replay_buffer_discard();
                                        self.toast("Save Last 30s turned off");
                                    }
                                } else if widgets::studio_button(
                                    ui,
                                    "Enable Save Last 30s",
                                    None,
                                    StudioButtonStyle::Subtle,
                                    24.0,
                                )
                                .clicked()
                                {
                                    self.arm_replay_buffer();
                                }

                                // 4. Capture Preview Toggle
                                let capturing = self.capturing_enabled;
                                if widgets::studio_button(
                                    ui,
                                    if capturing {
                                        "Stop Capture"
                                    } else {
                                        "Start Capture"
                                    },
                                    None,
                                    if capturing {
                                        StudioButtonStyle::Danger
                                    } else {
                                        StudioButtonStyle::Subtle
                                    },
                                    24.0,
                                )
                                .clicked()
                                {
                                    if capturing {
                                        self.stop_capture();
                                    } else {
                                        self.start_capture();
                                    }
                                }

                                // 5. Settings (Multi-Stream + Unified Chat)
                                if widgets::studio_button(
                                    ui,
                                    "Settings",
                                    Some(IconKind::Gear),
                                    StudioButtonStyle::Subtle,
                                    24.0,
                                )
                                .clicked()
                                {
                                    self.show_settings_modal = true;
                                }
                            });
                        },
                    );
            });
    }

    fn draw_add_source_modal(&mut self, ctx: &egui::Context) {
        let anim_t = self.add_source_open_spring.value.clamp(0.0, 1.0);
        if !self.show_add_source_modal && anim_t <= 0.01 {
            return;
        }
        if self.show_add_source_modal {
            self.drain_thumbnails(ctx);
        }

        let interactive = self.show_add_source_modal && !self.add_source_submitted;

        // Global Esc dismissal while modal is open (restores focus to '+' opener)
        if interactive && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.close_add_source_modal(true);
            return;
        }

        let vp = ctx.content_rect();
        let [modal_w, modal_h] = layout::compute_add_source_modal_size([vp.width(), vp.height()]);
        let slide_y = if self.reduced_motion {
            0.0
        } else {
            (1.0 - anim_t) * 18.0
        };

        // 1. Dimmed anchored backdrop scrim strictly BELOW the Foreground sheet (Order::Middle < Order::Foreground)
        let mut backdrop_dismissed = false;
        let scrim_alpha = (165.0 * anim_t).round() as u8;
        egui::Area::new(egui::Id::unique("add_source_backdrop_scrim"))
            .order(egui::Order::Middle)
            .fixed_pos(vp.min)
            .interactable(interactive)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(vp.size(), egui::Sense::click());
                ui.painter().rect_filled(
                    rect,
                    0.0,
                    Color32::from_rgba_unmultiplied(0, 0, 0, scrim_alpha),
                );
                if interactive && resp.clicked() {
                    backdrop_dismissed = true;
                }
            });

        if backdrop_dismissed {
            self.close_add_source_modal(true);
            return;
        }

        let mut close_clicked = false;
        let mut added_layer: Option<Layer> = None;
        let mut load_img_request: Option<(u64, String)> = None;
        let mut refresh_previews = false;
        let mut next_id = self.next_id;
        let mut alloc = || {
            let id = next_id;
            next_id += 1;
            id
        };

        let sheet_center = Pos2::new(vp.center().x, vp.center().y + slide_y);
        let sheet_pos = Pos2::new(
            (sheet_center.x - modal_w * 0.5).max(vp.left() + 12.0),
            (sheet_center.y - modal_h * 0.5).max(vp.top() + 12.0),
        );

        let surface_alpha = (255.0 * anim_t).round().clamp(0.0, 255.0) as u8;
        let sheet_fill = Color32::from_rgba_unmultiplied(
            theme::SURFACE.r(),
            theme::SURFACE.g(),
            theme::SURFACE.b(),
            surface_alpha,
        );
        let sheet_border = Color32::from_rgba_unmultiplied(
            theme::LINE.r(),
            theme::LINE.g(),
            theme::LINE.b(),
            surface_alpha,
        );

        // 2. Strictly bounded, centered anchored modal sheet (adapted from Linear 1379141033)
        egui::Area::new(egui::Id::unique("add_source_sheet_v2"))
            .order(egui::Order::Foreground)
            .fixed_pos(sheet_pos)
            .interactable(interactive)
            .show(ctx, |ui| {
                ui.multiply_opacity(anim_t);
                egui::Frame::new()
                    .fill(sheet_fill)
                    .stroke(Stroke::new(1.0, sheet_border))
                    .corner_radius(CornerRadius::same(12))
                    .shadow(egui::Shadow {
                        offset: [0, 12],
                        blur: 30,
                        spread: 2,
                        color: Color32::from_rgba_unmultiplied(0, 0, 0, (150.0 * anim_t) as u8),
                    })
                    .inner_margin(egui::Margin::same(14))
                    .show(ui, |ui| {
                        let inner_w = (modal_w - 28.0).max(260.0);
                        let inner_h = (modal_h - 28.0).max(260.0);
                        ui.set_min_size(egui::vec2(inner_w, inner_h));
                        ui.set_max_size(egui::vec2(inner_w, inner_h));

                        // Fixed non-scrolling header (Linear 1379141033: Title left, Close right)
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Add Source to Active Scene")
                                    .strong()
                                    .size(14.5)
                                    .color(theme::INK),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .add_sized(
                                            egui::vec2(64.0, 28.0),
                                            egui::Button::new(
                                                RichText::new("Close")
                                                    .size(12.0)
                                                    .color(theme::MUTED),
                                            ),
                                        )
                                        .on_hover_text("Close (Esc)")
                                        .clicked()
                                    {
                                        close_clicked = true;
                                    }
                                    if self.add_source_tab == AddSourceTab::Capture
                                        && ui
                                            .add_sized(
                                                egui::vec2(76.0, 28.0),
                                                egui::Button::new(
                                                    RichText::new("Refresh")
                                                        .size(12.0)
                                                        .color(theme::INK),
                                                ),
                                            )
                                            .clicked()
                                    {
                                        refresh_previews = true;
                                    }
                                },
                            );
                        });
                        ui.add_space(6.0);

                        // Category segmented control (Edits 1125356806 sliding spring pill)
                        ui.horizontal(|ui| {
                            if let Some(tab_idx) = widgets::segmented_control(
                                ui,
                                "add_source_tabs",
                                None,
                                &["Capture", "Web Overlay", "Image"],
                                self.add_source_tab.index(),
                                self.add_source_tab_spring.value,
                                30.0,
                                92.0,
                            ) {
                                self.add_source_tab = AddSourceTab::from_index(tab_idx);
                                self.add_source_tab_spring
                                    .set_target(tab_idx as f32, self.reduced_motion);
                                self.add_source_focus_idx = 0;
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.add_space(6.0);
                                    ui.label(
                                        RichText::new("Arrows · Enter · Esc")
                                            .monospace()
                                            .size(10.5)
                                            .color(theme::MUTED),
                                    );
                                },
                            );
                        });
                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(4.0);

                        match self.add_source_tab {
                            AddSourceTab::Capture => {
                                // Inline search input (Linear 1379141033: preserves caret & query across layout)
                                let mut search_focused = false;
                                ui.horizontal(|ui| {
                                    let clear_w = if self.add_source_search.is_empty() {
                                        0.0
                                    } else {
                                        56.0
                                    };
                                    let edit_w = (inner_w - clear_w - 8.0).max(160.0);
                                    let search_resp = ui.add_sized(
                                        egui::vec2(edit_w, 30.0),
                                        egui::TextEdit::singleline(&mut self.add_source_search)
                                            .hint_text("Filter displays, games, or open windows..."),
                                    );
                                    if self.add_source_just_opened {
                                        search_resp.request_focus();
                                        self.add_source_just_opened = false;
                                    }
                                    search_focused = search_resp.has_focus();
                                    if !self.add_source_search.is_empty()
                                        && ui
                                            .add_sized(
                                                egui::vec2(48.0, 30.0),
                                                egui::Button::new("Clear"),
                                            )
                                            .clicked()
                                    {
                                        self.add_source_search.clear();
                                        self.add_source_focus_idx = 0;
                                    }
                                });
                                ui.add_space(6.0);

                                let query = self.add_source_search.trim().to_lowercase();
                                let filtered_monitors: Vec<usize> = self
                                    .monitors
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, m)| {
                                        query.is_empty()
                                            || m.name.to_lowercase().contains(&query)
                                    })
                                    .map(|(i, _)| i)
                                    .collect();
                                let filtered_windows: Vec<usize> = self
                                    .windows
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, w)| {
                                        query.is_empty()
                                            || w.title.to_lowercase().contains(&query)
                                            || w.process_name.to_lowercase().contains(&query)
                                    })
                                    .map(|(i, _)| i)
                                    .collect();

                                let total_items =
                                    filtered_monitors.len() + filtered_windows.len();
                                if total_items == 0 {
                                    self.add_source_focus_idx = 0;
                                } else if self.add_source_focus_idx >= total_items {
                                    self.add_source_focus_idx = total_items - 1;
                                }

                                let gap = 10.0;
                                let scroll_w = (inner_w - 10.0).max(200.0);
                                let (cols, card_w) =
                                    layout::compute_source_grid_layout(scroll_w, gap);

                                // Keyboard navigation inside the picker grid (Arrows + Enter)
                                let mut enter_activate = false;
                                if interactive && total_items > 0 {
                                    ctx.input(|i| {
                                        if i.key_pressed(egui::Key::ArrowDown) {
                                            self.add_source_focus_idx = layout::step_grid_focus(
                                                self.add_source_focus_idx,
                                                total_items,
                                                cols,
                                                layout::GridNavDir::Down,
                                            );
                                        } else if i.key_pressed(egui::Key::ArrowUp) {
                                            self.add_source_focus_idx = layout::step_grid_focus(
                                                self.add_source_focus_idx,
                                                total_items,
                                                cols,
                                                layout::GridNavDir::Up,
                                            );
                                        } else if !search_focused
                                            && i.key_pressed(egui::Key::ArrowRight)
                                        {
                                            self.add_source_focus_idx = layout::step_grid_focus(
                                                self.add_source_focus_idx,
                                                total_items,
                                                cols,
                                                layout::GridNavDir::Right,
                                            );
                                        } else if !search_focused
                                            && i.key_pressed(egui::Key::ArrowLeft)
                                        {
                                            self.add_source_focus_idx = layout::step_grid_focus(
                                                self.add_source_focus_idx,
                                                total_items,
                                                cols,
                                                layout::GridNavDir::Left,
                                            );
                                        } else if i.key_pressed(egui::Key::Enter) {
                                            enter_activate = true;
                                        }
                                    });
                                }

                                if enter_activate && total_items > 0 {
                                    if self.add_source_focus_idx < filtered_monitors.len() {
                                        let mon_idx =
                                            filtered_monitors[self.add_source_focus_idx];
                                        if let Some(mon) = self.monitors.get(mon_idx) {
                                            let id = alloc();
                                            added_layer = Some(Layer {
                                                id,
                                                name: mon.name.clone(),
                                                kind: LayerKind::DisplayCapture {
                                                    monitor_index: mon_idx,
                                                },
                                                transform: LayerTransform::fullscreen_stretch(),
                                                vertical_transform: None,
                                                visible: true,
                                                visible_vertical: true,
                                                locked: false,
                                            });
                                        }
                                    } else {
                                        let w_pos =
                                            self.add_source_focus_idx - filtered_monitors.len();
                                        let win_idx = filtered_windows[w_pos];
                                        if let Some(win) = self.windows.get(win_idx) {
                                            let id = alloc();
                                            added_layer = Some(Layer {
                                                id,
                                                name: win.title.clone(),
                                                kind: LayerKind::WindowCapture {
                                                    hwnd: win.hwnd,
                                                    title: win.title.clone(),
                                                },
                                                transform: LayerTransform::fullscreen_stretch(),
                                                vertical_transform: None,
                                                visible: true,
                                                visible_vertical: true,
                                                locked: false,
                                            });
                                        }
                                    }
                                }

                                let scroll_h = (ui.available_height() - 4.0).max(120.0);
                                egui::ScrollArea::vertical()
                                    .id_salt("add_source_capture_scroll_v2")
                                    .auto_shrink([false, false])
                                    .max_height(scroll_h)
                                    .show(ui, |ui| {
                                        ui.set_max_width(scroll_w);

                                        if total_items == 0 {
                                            ui.add_space(24.0);
                                            ui.vertical_centered(|ui| {
                                                ui.label(
                                                    RichText::new(
                                                        "No matching displays or open windows.",
                                                    )
                                                    .size(12.5)
                                                    .color(theme::MUTED),
                                                );
                                            });
                                        }

                                        if !filtered_monitors.is_empty() {
                                            ui.label(
                                                RichText::new("SCREENS / DISPLAYS")
                                                    .strong()
                                                    .size(11.0)
                                                    .color(theme::MUTED),
                                            );
                                            ui.add_space(4.0);
                                            for (row_idx, chunk) in
                                                filtered_monitors.chunks(cols).enumerate()
                                            {
                                                ui.horizontal(|ui| {
                                                    ui.spacing_mut().item_spacing.x = gap;
                                                    for (col_idx, &mon_idx) in
                                                        chunk.iter().enumerate()
                                                    {
                                                        let flat_idx = row_idx * cols + col_idx;
                                                        let mon = &self.monitors[mon_idx];
                                                        let tex = self
                                                            .source_thumbs
                                                            .get(&ThumbKey::Monitor(mon_idx))
                                                            .map(TextureHandle::id);
                                                        let sub = format!(
                                                            "{}x{} · {} Hz",
                                                            mon.width,
                                                            mon.height,
                                                            mon.refresh_rate_hz
                                                        );
                                                        let is_focused =
                                                            flat_idx == self.add_source_focus_idx;
                                                        let resp = widgets::source_preview_card(
                                                            ui,
                                                            tex,
                                                            &mon.name,
                                                            &sub,
                                                            card_w,
                                                            is_focused,
                                                        );
                                                        if resp.hovered() {
                                                            self.add_source_focus_idx = flat_idx;
                                                        }
                                                        if resp.clicked() && added_layer.is_none() {
                                                            let id = alloc();
                                                            added_layer = Some(Layer {
                                                                id,
                                                                name: mon.name.clone(),
                                                                kind: LayerKind::DisplayCapture {
                                                                    monitor_index: mon_idx,
                                                                },
                                                                transform:
                                                                    LayerTransform::fullscreen_stretch(),
                                                                vertical_transform: None,
                                                                visible: true,
                                                                visible_vertical: true,
                                                                locked: false,
                                                            });
                                                        }
                                                    }
                                                });
                                                ui.add_space(6.0);
                                            }
                                        }

                                        if !filtered_windows.is_empty() {
                                            ui.add_space(4.0);
                                            ui.label(
                                                RichText::new("GAMES & OPEN WINDOWS")
                                                    .strong()
                                                    .size(11.0)
                                                    .color(theme::MUTED),
                                            );
                                            ui.add_space(4.0);
                                            for (row_idx, chunk) in
                                                filtered_windows.chunks(cols).enumerate()
                                            {
                                                ui.horizontal(|ui| {
                                                    ui.spacing_mut().item_spacing.x = gap;
                                                    for (col_idx, &win_idx) in
                                                        chunk.iter().enumerate()
                                                    {
                                                        let flat_idx = filtered_monitors.len()
                                                            + row_idx * cols
                                                            + col_idx;
                                                        let win = &self.windows[win_idx];
                                                        let tex = self
                                                            .source_thumbs
                                                            .get(&ThumbKey::Window(win.hwnd))
                                                            .map(TextureHandle::id);
                                                        let sub = if win.process_name.is_empty() {
                                                            "Window".to_owned()
                                                        } else {
                                                            win.process_name.clone()
                                                        };
                                                        let is_focused =
                                                            flat_idx == self.add_source_focus_idx;
                                                        let resp = widgets::source_preview_card(
                                                            ui,
                                                            tex,
                                                            &win.title,
                                                            &sub,
                                                            card_w,
                                                            is_focused,
                                                        );
                                                        if resp.hovered() {
                                                            self.add_source_focus_idx = flat_idx;
                                                        }
                                                        if resp.clicked() && added_layer.is_none() {
                                                            let id = alloc();
                                                            added_layer = Some(Layer {
                                                                id,
                                                                name: win.title.clone(),
                                                                kind: LayerKind::WindowCapture {
                                                                    hwnd: win.hwnd,
                                                                    title: win.title.clone(),
                                                                },
                                                                transform:
                                                                    LayerTransform::fullscreen_stretch(),
                                                                vertical_transform: None,
                                                                visible: true,
                                                                visible_vertical: true,
                                                                locked: false,
                                                            });
                                                        }
                                                    }
                                                });
                                                ui.add_space(6.0);
                                            }
                                        }
                                    });
                            }
                            AddSourceTab::WebOverlay => {
                                self.add_source_just_opened = false;
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(
                                            "IMPORT EXTENSION / BROWSER OVERLAY",
                                        )
                                        .strong()
                                        .size(11.5)
                                        .color(theme::ACCENT),
                                    )
                                    .wrap(),
                                );
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(
                                            "Paste any OBS, StreamElements, or Valorant Rank Overlay URL — renders directly onto the GPU canvas with transparent alpha.",
                                        )
                                        .size(11.5)
                                        .color(theme::MUTED),
                                    )
                                    .wrap(),
                                );
                                ui.add_space(10.0);

                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Name").size(12.0).color(theme::MUTED),
                                    );
                                    ui.add_sized(
                                        egui::vec2(210.0, 28.0),
                                        egui::TextEdit::singleline(&mut self.ext_name_draft)
                                            .hint_text("Valorant Rank Overlay"),
                                    );
                                });
                                ui.add_space(6.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new("Refresh").size(12.0).color(theme::MUTED),
                                    );
                                    for &(secs, lbl) in
                                        &[(60u32, "60s"), (90, "90s (Rec)"), (180, "3 min")]
                                    {
                                        if widgets::filter_pill(
                                            ui,
                                            lbl,
                                            self.ext_refresh_draft == secs,
                                            theme::ACCENT,
                                        )
                                        .clicked()
                                        {
                                            self.ext_refresh_draft = secs;
                                        }
                                    }
                                });
                                ui.add_space(6.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new("Size").size(12.0).color(theme::MUTED),
                                    );
                                    for &(w, h, lbl) in &[
                                        (520u32, 160u32, "Rank Pill (520x160)"),
                                        (640, 360, "Widget (640x360)"),
                                        (1280, 720, "Full (1280x720)"),
                                    ] {
                                        let active = self.ext_width_draft == w
                                            && self.ext_height_draft == h;
                                        if widgets::filter_pill(ui, lbl, active, theme::ACCENT)
                                            .clicked()
                                        {
                                            self.ext_width_draft = w;
                                            self.ext_height_draft = h;
                                        }
                                    }
                                });
                                ui.add_space(10.0);
                                ui.label(
                                    RichText::new("Browser Source URL")
                                        .size(12.0)
                                        .color(theme::MUTED),
                                );
                                let url_resp = ui.add_sized(
                                    egui::vec2(inner_w - 4.0, 30.0),
                                    egui::TextEdit::singleline(&mut self.ext_url_draft)
                                        .hint_text(
                                            "https://... (OBS Browser Source / StreamElements URL)",
                                        ),
                                );
                                let submit_url = url_resp.lost_focus()
                                    && ctx.input(|i| i.key_pressed(egui::Key::Enter));
                                ui.add_space(10.0);
                                if (widgets::studio_button(
                                    ui,
                                    "Import & Connect Overlay",
                                    Some(IconKind::Globe),
                                    StudioButtonStyle::Primary,
                                    32.0,
                                )
                                .clicked()
                                    || submit_url)
                                    && added_layer.is_none()
                                {
                                    match validate_overlay_url(&self.ext_url_draft) {
                                        Ok(valid_url) => {
                                            let id = alloc();
                                            let name = if self.ext_name_draft.trim().is_empty() {
                                                "Web Extension".to_owned()
                                            } else {
                                                self.ext_name_draft.trim().to_owned()
                                            };
                                            let canvas = self.canvas_dimensions(self.active_canvas);
                                            let nw = (self.ext_width_draft as f32
                                                / canvas[0] as f32)
                                                .clamp(0.15, 1.0);
                                            let nh = (self.ext_height_draft as f32
                                                / canvas[1] as f32)
                                                .clamp(0.08, 1.0);
                                            added_layer = Some(Layer {
                                                id,
                                                name,
                                                kind: LayerKind::WebOverlay {
                                                    url: valid_url,
                                                    width: self.ext_width_draft,
                                                    height: self.ext_height_draft,
                                                    refresh_secs: self.ext_refresh_draft,
                                                },
                                                transform: LayerTransform::from_box(
                                                    0.03, 0.04, nw, nh, 1.0, 0.0,
                                                ),
                                                vertical_transform: None,
                                                visible: true,
                                                visible_vertical: true,
                                                locked: false,
                                            });
                                            self.ext_url_draft.clear();
                                        }
                                        Err(err) => {
                                            self.capture_error = Some(err.to_string());
                                        }
                                    }
                                }
                            }
                            AddSourceTab::Image => {
                                self.add_source_just_opened = false;
                                ui.label(
                                    RichText::new("IMAGE OVERLAY (PNG / JPG / WEBP / BMP)")
                                        .strong()
                                        .size(11.5)
                                        .color(theme::MUTED),
                                );
                                ui.add_space(8.0);
                                let picker_open = self.image_picker_rx.is_some();
                                if widgets::studio_button(
                                    ui,
                                    if picker_open {
                                        "Waiting for File Explorer..."
                                    } else {
                                        "Choose Image from PC"
                                    },
                                    Some(IconKind::Image),
                                    StudioButtonStyle::Primary,
                                    34.0,
                                )
                                .clicked()
                                    && !picker_open
                                {
                                    self.spawn_image_file_picker(true);
                                }
                                ui.add_space(10.0);
                                ui.label(
                                    RichText::new("Or browse / paste a file path:")
                                        .size(11.5)
                                        .color(theme::MUTED),
                                );
                                ui.add_space(4.0);
                                let mut submit_img = false;
                                let mut browse_only = false;
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    let btn_w = 78.0;
                                    let add_w = 56.0;
                                    let edit_w = (inner_w - btn_w - add_w - 16.0).max(120.0);
                                    let img_resp = ui.add_sized(
                                        egui::vec2(edit_w, 30.0),
                                        egui::TextEdit::singleline(&mut self.image_path_draft)
                                            .hint_text(r"D:\path\to\logo.png"),
                                    );
                                    if img_resp.lost_focus()
                                        && ctx.input(|i| i.key_pressed(egui::Key::Enter))
                                    {
                                        submit_img = true;
                                    }
                                    if ui
                                        .add_enabled(
                                            !picker_open,
                                            egui::Button::new("Browse...")
                                                .min_size(egui::vec2(btn_w, 30.0)),
                                        )
                                        .clicked()
                                    {
                                        browse_only = true;
                                    }
                                    if ui
                                        .add_sized(egui::vec2(add_w, 30.0), egui::Button::new("Add"))
                                        .clicked()
                                    {
                                        if self.image_path_draft.trim().is_empty() {
                                            browse_only = true;
                                        } else {
                                            submit_img = true;
                                        }
                                    }
                                });
                                if browse_only && !picker_open {
                                    self.spawn_image_file_picker(
                                        self.image_path_draft.trim().is_empty(),
                                    );
                                }
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(
                                        "Tip: You can also drag and drop any PNG, JPG, or WEBP directly onto VantaCast.",
                                    )
                                    .size(11.0)
                                    .color(theme::MUTED),
                                );
                                if submit_img
                                    && !self.image_path_draft.trim().is_empty()
                                    && added_layer.is_none()
                                {
                                    let path_str = self
                                        .image_path_draft
                                        .trim()
                                        .trim_matches('"')
                                        .to_owned();
                                    let id = alloc();
                                    let fname = Path::new(&path_str)
                                        .file_name()
                                        .and_then(|s| s.to_str())
                                        .unwrap_or("Image Overlay")
                                        .to_owned();
                                    added_layer = Some(Layer {
                                        id,
                                        name: fname,
                                        kind: LayerKind::ImageOverlay {
                                            path: path_str.clone(),
                                        },
                                        transform: LayerTransform::from_box(
                                            0.72, 0.05, 0.24, 0.24, 1.0, 0.03,
                                        ),
                                        vertical_transform: None,
                                        visible: true,
                                        visible_vertical: true,
                                        locked: false,
                                    });
                                    load_img_request = Some((id, path_str));
                                }

                                ui.add_space(16.0);
                                ui.separator();
                                ui.add_space(8.0);
                                ui.label(
                                    RichText::new("SOLID CARD BACKDROP")
                                        .strong()
                                        .size(11.5)
                                        .color(theme::MUTED),
                                );
                                ui.add_space(6.0);
                                if widgets::studio_button(
                                    ui,
                                    "+ Add Accent Card Backdrop",
                                    None,
                                    StudioButtonStyle::Subtle,
                                    32.0,
                                )
                                .clicked()
                                    && added_layer.is_none()
                                {
                                    let id = alloc();
                                    added_layer = Some(Layer {
                                        id,
                                        name: "Accent Card".to_owned(),
                                        kind: LayerKind::SolidColor {
                                            rgba: [0.09, 0.13, 0.19, 0.92],
                                        },
                                        transform: LayerTransform::from_box(
                                            0.68, 0.68, 0.28, 0.26, 1.0, 0.04,
                                        ),
                                        vertical_transform: None,
                                        visible: true,
                                        visible_vertical: true,
                                        locked: false,
                                    });
                                }
                            }
                        }
                    });
            });

        self.next_id = next_id;

        if refresh_previews {
            self.monitors = list_monitors().unwrap_or_default();
            self.windows = list_windows().unwrap_or_default();
            self.spawn_thumbnail_capture();
        }

        if let Some(layer) = added_layer {
            self.add_source_submitted = true;
            let new_id = layer.id;
            if let Some((img_id, path_str)) = load_img_request
                && let (Some(state), Some(comp)) = (&self.wgpu_state, &mut self.compositor)
            {
                match comp.load_image_layer_rgba(
                    &state.device,
                    &state.queue,
                    img_id,
                    Path::new(&path_str),
                ) {
                    Ok((w, h, rgba)) => {
                        let upload = GpuOverlayUpload {
                            layer_id: img_id,
                            width: w,
                            height: h,
                            rgba,
                        };
                        self.push_overlay_to_gpu_streams(&upload);
                        self.overlay_pixel_cache.insert(img_id, upload);
                    }
                    Err(err) => {
                        self.capture_error = Some(err.to_string());
                        self.close_add_source_modal(true);
                        return;
                    }
                }
            }
            if let Some(scene) = self.scenes.get_mut(self.active_scene) {
                scene.layers.push(layer);
            }
            self.selected_layer_id = Some(new_id);
            self.image_path_draft.clear();
            self.canvas_dirty = true;
            self.sync_scene_captures();
            self.close_add_source_modal(true);
        } else if close_clicked {
            self.close_add_source_modal(true);
        }
    }

    fn draw_settings_modal(&mut self, ctx: &egui::Context) {
        if !self.show_settings_modal {
            return;
        }

        let mut open = self.show_settings_modal;
        if !self.show_tikfinity_confirm_modal
            && ctx.input(|i| i.key_pressed(egui::Key::Escape))
        {
            self.show_settings_modal = false;
            return;
        }
        let mut toast_msg: Option<String> = None;

        egui::Window::new("VantaCast Studio Settings")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(580.0)
            .default_height(480.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if widgets::filter_pill(
                        ui,
                        "Multi-Stream (RTMP)",
                        self.settings_tab == SettingsTab::MultiStream,
                        theme::ACCENT,
                    )
                    .clicked()
                    {
                        self.settings_tab = SettingsTab::MultiStream;
                    }
                    if widgets::filter_pill(
                        ui,
                        "Unified Live Chat",
                        self.settings_tab == SettingsTab::LiveChat,
                        theme::TWITCH,
                    )
                    .clicked()
                    {
                        self.settings_tab = SettingsTab::LiveChat;
                    }
                    if widgets::filter_pill(
                        ui,
                        "Hotkeys & Storage",
                        self.settings_tab == SettingsTab::HotkeysStorage,
                        theme::OK,
                    )
                    .clicked()
                    {
                        self.settings_tab = SettingsTab::HotkeysStorage;
                    }
                });
                ui.separator();

                match self.settings_tab {
                    SettingsTab::MultiStream => {
                        ui.label(
                            RichText::new(format!(
                                "Dual-Canvas Multi-Stream on {}: platforms on the same canvas share 1 hardware encode (e.g. Twitch/YT/Kick on 16:9 + TikTok on separate 9:16).",
                                self.hw_encoder_name
                            ))
                            .size(12.0)
                            .color(theme::MUTED),
                        );
                        ui.add_space(6.0);

                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Video Bitrate:").size(12.0).color(theme::INK));
                            for &(kbps, label) in &[
                                (3500, "3500 kbps"),
                                (6000, "6000 kbps (1080p60)"),
                                (8000, "8000 kbps"),
                            ] {
                                if widgets::filter_pill(
                                    ui,
                                    label,
                                    self.stream_bitrate_kbps == kbps,
                                    theme::ACCENT,
                                )
                                .clicked()
                                {
                                    self.stream_bitrate_kbps = kbps;
                                }
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.checkbox(&mut self.show_stream_keys, "Show Keys");
                            });
                        });
                        ui.add_space(6.0);

                        let is_live = self.is_streaming();
                        let mut remove_idx: Option<usize> = None;

                        egui::ScrollArea::vertical()
                            .id_salt("stream_targets_scroll")
                            .max_height(310.0)
                            .show(ui, |ui| {
                                for (idx, target) in self.stream_targets.iter_mut().enumerate() {
                                    egui::Frame::new()
                                        .fill(theme::ELEVATED)
                                        .stroke(Stroke::new(
                                            1.0,
                                            if target.enabled {
                                                stream_platform_color(target.platform)
                                            } else {
                                                theme::LINE
                                            },
                                        ))
                                        .corner_radius(CornerRadius::same(6))
                                        .inner_margin(egui::Margin::same(8))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.add_enabled(
                                                    !is_live,
                                                    egui::Checkbox::without_text(&mut target.enabled),
                                                );
                                                icons::draw_stream_platform_logo(
                                                    ui,
                                                    target.platform,
                                                    18.0,
                                                );
                                                ui.label(
                                                    RichText::new(&target.name)
                                                        .strong()
                                                        .size(12.5)
                                                        .color(theme::INK),
                                                );
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        if idx >= 4
                                                            && !is_live
                                                            && ui.small_button("Remove").clicked()
                                                        {
                                                            remove_idx = Some(idx);
                                                        }
                                                        ui.add_enabled_ui(!is_live, |ui| {
                                                            if widgets::filter_pill(
                                                                ui,
                                                                "9:16",
                                                                target.canvas
                                                                    == CanvasTarget::Vertical,
                                                                theme::TIKTOK,
                                                            )
                                                            .on_hover_text(
                                                                "Send the Vertical 9:16 TikTok screen to this platform",
                                                            )
                                                            .clicked()
                                                            {
                                                                target.canvas =
                                                                    CanvasTarget::Vertical;
                                                            }
                                                            if widgets::filter_pill(
                                                                ui,
                                                                "16:9",
                                                                target.canvas
                                                                    == CanvasTarget::Landscape,
                                                                theme::TWITCH,
                                                            )
                                                            .on_hover_text(
                                                                "Send the Landscape 16:9 Twitch screen to this platform",
                                                            )
                                                            .clicked()
                                                            {
                                                                target.canvas =
                                                                    CanvasTarget::Landscape;
                                                            }
                                                        });
                                                    },
                                                );
                                            });
                                            ui.add_space(4.0);
                                            ui.horizontal(|ui| {
                                                ui.label(
                                                    RichText::new("Server")
                                                        .monospace()
                                                        .size(11.0)
                                                        .color(theme::MUTED),
                                                );
                                                ui.add_enabled(
                                                    !is_live,
                                                    egui::TextEdit::singleline(&mut target.ingest_url)
                                                        .desired_width(ui.available_width()),
                                                );
                                            });
                                            ui.horizontal(|ui| {
                                                ui.label(
                                                    RichText::new("Key   ")
                                                        .monospace()
                                                        .size(11.0)
                                                        .color(theme::MUTED),
                                                );
                                                let has_dash =
                                                    connect::platform_stream_key_url(target.platform)
                                                        .is_some();
                                                let btn_reserve = if has_dash { 150.0 } else { 62.0 };
                                                ui.add_enabled(
                                                    !is_live,
                                                    egui::TextEdit::singleline(&mut target.stream_key)
                                                        .password(!self.show_stream_keys)
                                                        .hint_text("Paste platform stream key...")
                                                        .desired_width(
                                                            (ui.available_width() - btn_reserve)
                                                                .max(120.0),
                                                        ),
                                                );
                                                if ui
                                                    .add_enabled(
                                                        !is_live,
                                                        egui::Button::new("Paste"),
                                                    )
                                                    .on_hover_text(
                                                        "Paste stream key from clipboard and enable platform",
                                                    )
                                                    .clicked()
                                                {
                                                    if let Some(clip) = connect::read_clipboard_text()
                                                    {
                                                        target.stream_key = clip;
                                                        target.enabled = true;
                                                        toast_msg = Some(format!(
                                                            "Pasted {} stream key & enabled",
                                                            target.name
                                                        ));
                                                    } else {
                                                        toast_msg = Some(
                                                            "Clipboard is empty — copy your key first"
                                                                .to_owned(),
                                                        );
                                                    }
                                                }
                                                if let Some(url) =
                                                    connect::platform_stream_key_url(target.platform)
                                                    && ui
                                                        .button("Get Key")
                                                        .on_hover_text(format!(
                                                            "Open {} Stream Key settings in your browser",
                                                            target.name
                                                        ))
                                                        .clicked()
                                                {
                                                    match connect::open_url_in_browser(url) {
                                                        Ok(()) => {
                                                            toast_msg = Some(format!(
                                                                "Opened {} stream settings — copy key & click Paste",
                                                                target.name
                                                            ));
                                                        }
                                                        Err(e) => toast_msg = Some(e),
                                                    }
                                                }
                                            });
                                        });
                                    ui.add_space(5.0);
                                }
                            });

                        if let Some(idx) = remove_idx {
                            self.stream_targets.remove(idx);
                        }

                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(!is_live, egui::Button::new("+ Add Custom RTMP"))
                                .clicked()
                            {
                                let id = self.next_target_id;
                                self.next_target_id += 1;
                                self.stream_targets.push(StreamTarget {
                                    id,
                                    platform: StreamPlatform::Custom,
                                    name: format!("Custom RTMP {}", id - 9),
                                    ingest_url: StreamPlatform::Custom
                                        .default_ingest_url()
                                        .to_owned(),
                                    stream_key: String::new(),
                                    enabled: true,
                                    canvas: CanvasTarget::Landscape,
                                });
                            }
                            ui.label(
                                RichText::new(
                                    "Pick 16:9 or 9:16 per platform to send separate Twitch & TikTok screens.",
                                )
                                .size(11.0)
                                .color(theme::MUTED),
                            );
                        });
                    }
                    SettingsTab::LiveChat => {
                        egui::ScrollArea::vertical()
                            .id_salt("live_chat_settings_scroll")
                            .max_height(400.0)
                            .show(ui, |ui| {
                        // 1. Twitch IRC Card
                        let tw_status = self.chat_manager.twitch_status();
                        let tw_connected = !matches!(tw_status, PlatformConnectionState::Disconnected);
                        egui::Frame::new()
                            .fill(theme::ELEVATED)
                            .stroke(Stroke::new(1.0, theme::TWITCH))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    icons::draw_chat_platform_logo(ui, ChatPlatform::Twitch, 18.0);
                                    ui.label(
                                        RichText::new("Twitch Live Chat (Zero-Login Read-Only or OAuth)")
                                            .strong()
                                            .size(12.5)
                                            .color(theme::INK),
                                    );
                                });
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new("Channel:").size(12.0).color(theme::MUTED));
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.twitch_channel_draft)
                                            .hint_text("e.g. shroud or twitch.tv/yourname")
                                            .desired_width(220.0),
                                    );
                                    if tw_connected {
                                        if ui.button("Disconnect").clicked() {
                                            self.chat_manager.disconnect_twitch();
                                            toast_msg = Some("Disconnected Twitch chat".to_owned());
                                        }
                                    } else if ui.button("Connect Twitch").clicked() {
                                        match self.chat_manager.connect_twitch(
                                            &self.twitch_channel_draft,
                                            Some(&self.twitch_username_draft),
                                            Some(&self.twitch_oauth_draft),
                                        ) {
                                            Ok(()) => {
                                                toast_msg = Some("Connecting to Twitch chat...".to_owned());
                                            }
                                            Err(err) => {
                                                toast_msg = Some(err.to_string());
                                            }
                                        }
                                    }
                                });
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Optional Reply:")
                                            .size(11.0)
                                            .color(theme::MUTED),
                                    );
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.twitch_username_draft)
                                            .hint_text("Twitch user")
                                            .desired_width(105.0),
                                    );
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.twitch_oauth_draft)
                                            .password(true)
                                            .hint_text("oauth:token (optional)")
                                            .desired_width(135.0),
                                    );
                                    if ui
                                        .small_button("Paste")
                                        .on_hover_text("Paste Twitch Access Token from clipboard")
                                        .clicked()
                                    {
                                        if let Some(tok) = connect::read_clipboard_text()
                                            .and_then(|s| connect::normalize_twitch_oauth_token(&s))
                                        {
                                            self.twitch_oauth_draft = tok;
                                            toast_msg =
                                                Some("Pasted Twitch chat auth token".to_owned());
                                        } else {
                                            toast_msg =
                                                Some("Clipboard is empty".to_owned());
                                        }
                                    }
                                    if ui
                                        .small_button("Get Auth")
                                        .on_hover_text(
                                            "Opens twitchtokengenerator.com — pick 'Bot Chat Token', copy Access Token, then click Paste",
                                        )
                                        .clicked()
                                    {
                                        match connect::open_url_in_browser(
                                            connect::TWITCH_CHAT_OAUTH_URL,
                                        ) {
                                            Ok(()) => {
                                                toast_msg = Some(
                                                    "Opened Twitch Token Generator — pick Bot Chat Token, copy Access Token & click Paste"
                                                        .to_owned(),
                                                );
                                            }
                                            Err(e) => toast_msg = Some(e),
                                        }
                                    }
                                });
                                ui.label(
                                    RichText::new(format!("Status: {:?}", tw_status))
                                        .monospace()
                                        .size(10.5)
                                        .color(theme::MUTED),
                                );
                            });

                        ui.add_space(7.0);

                        // 2. YouTube Live Chat Card (Zero-Login InnerTube)
                        let yt_status = self.chat_manager.youtube_status();
                        let yt_connected = !matches!(yt_status, PlatformConnectionState::Disconnected);
                        egui::Frame::new()
                            .fill(theme::ELEVATED)
                            .stroke(Stroke::new(1.0, theme::YOUTUBE))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    icons::draw_chat_platform_logo(ui, ChatPlatform::YouTube, 18.0);
                                    ui.label(
                                        RichText::new("YouTube Live Chat (Zero-Login)")
                                            .strong()
                                            .size(12.5)
                                            .color(theme::INK),
                                    );
                                });
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new("Channel / URL:").size(12.0).color(theme::MUTED));
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.youtube_channel_draft)
                                            .hint_text("@LofiGirl or youtube.com/watch?v=...")
                                            .desired_width(230.0),
                                    );
                                    if yt_connected {
                                        if ui.button("Disconnect").clicked() {
                                            self.chat_manager.disconnect_youtube();
                                            toast_msg = Some("Disconnected YouTube chat".to_owned());
                                        }
                                    } else if ui.button("Connect YouTube").clicked() {
                                        match self.chat_manager.connect_youtube(&self.youtube_channel_draft) {
                                            Ok(()) => {
                                                toast_msg = Some("Connecting to YouTube live chat...".to_owned());
                                            }
                                            Err(err) => {
                                                toast_msg = Some(err.to_string());
                                            }
                                        }
                                    }
                                });
                                ui.label(
                                    RichText::new(format!("Status: {:?}", yt_status))
                                        .monospace()
                                        .size(10.5)
                                        .color(theme::MUTED),
                                );
                            });

                        ui.add_space(7.0);

                        // 3. Kick Live Chat Card (Zero-Login)
                        let kk_status = self.chat_manager.kick_status();
                        let kk_connected = !matches!(kk_status, PlatformConnectionState::Disconnected);
                        egui::Frame::new()
                            .fill(theme::ELEVATED)
                            .stroke(Stroke::new(1.0, theme::KICK))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    icons::draw_chat_platform_logo(ui, ChatPlatform::Kick, 18.0);
                                    ui.label(
                                        RichText::new("Kick Live Chat (Zero-Login)")
                                            .strong()
                                            .size(12.5)
                                            .color(theme::INK),
                                    );
                                });
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new("Channel:").size(12.0).color(theme::MUTED));
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.kick_channel_draft)
                                            .hint_text("e.g. xqc or kick.com/yourname")
                                            .desired_width(230.0),
                                    );
                                    if kk_connected {
                                        if ui.button("Disconnect").clicked() {
                                            self.chat_manager.disconnect_kick();
                                            toast_msg = Some("Disconnected Kick chat".to_owned());
                                        }
                                    } else if ui.button("Connect Kick").clicked() {
                                        match self.chat_manager.connect_kick(&self.kick_channel_draft) {
                                            Ok(()) => {
                                                toast_msg = Some("Connecting to Kick live chat...".to_owned());
                                            }
                                            Err(err) => {
                                                toast_msg = Some(err.to_string());
                                            }
                                        }
                                    }
                                });
                                ui.label(
                                    RichText::new(format!("Status: {:?}", kk_status))
                                        .monospace()
                                        .size(10.5)
                                        .color(theme::MUTED),
                                );
                            });

                        ui.add_space(7.0);

                        // 4. TikTok Live Card — Clean 1-Click TikFinity Connect (Warning shown in popup modal!)
                        let tt_status = self.chat_manager.tiktok_status();
                        let tt_connected = !matches!(tt_status, PlatformConnectionState::Disconnected);
                        egui::Frame::new()
                            .fill(theme::ELEVATED)
                            .stroke(Stroke::new(1.0, theme::TIKTOK))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    icons::draw_chat_platform_logo(ui, ChatPlatform::TikTok, 18.0);
                                    ui.label(
                                        RichText::new("TikTok Live Chat (1-Click TikFinity Relay)")
                                            .strong()
                                            .size(12.5)
                                            .color(theme::INK),
                                    );
                                });
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Relay:")
                                            .size(11.5)
                                            .color(theme::MUTED),
                                    );
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.tiktok_bridge_draft)
                                            .hint_text("ws://127.0.0.1:21213/")
                                            .desired_width(210.0),
                                    );
                                    if tt_connected {
                                        if ui.button("Disconnect").clicked() {
                                            self.chat_manager.disconnect_tiktok();
                                            toast_msg = Some("Disconnected TikTok relay".to_owned());
                                        }
                                    } else if ui.button("1-Click Connect TikTok").clicked() {
                                        self.show_tikfinity_confirm_modal = true;
                                    }
                                });
                                ui.label(
                                    RichText::new(format!("Status: {:?}", tt_status))
                                        .monospace()
                                        .size(10.5)
                                        .color(theme::MUTED),
                                );
                            });

                        ui.add_space(6.0);
                        ui.checkbox(
                            &mut self.auto_connect_chat,
                            "Auto-connect saved Twitch / YouTube / Kick chat when app launches",
                        );

                        ui.add_space(6.0);
                        if ui
                            .button("Preview Merged 4-Platform Chat & Badges")
                            .clicked()
                        {
                            self.push_chat_message(UnifiedChatMessage {
                                platform: ChatPlatform::Twitch,
                                author: "NightMod".to_owned(),
                                author_rgb: [169, 112, 255],
                                badges: vec![ChatBadge::Moderator, ChatBadge::Subscriber],
                                body: "Twitch chat with Glitch logo, Mod sword, and Sub star!".to_owned(),
                            });
                            self.push_chat_message(UnifiedChatMessage {
                                platform: ChatPlatform::YouTube,
                                author: "LofiFan".to_owned(),
                                author_rgb: [255, 86, 86],
                                badges: vec![ChatBadge::Subscriber],
                                body: "YouTube Live coming in crisp!".to_owned(),
                            });
                            self.push_chat_message(UnifiedChatMessage {
                                platform: ChatPlatform::Kick,
                                author: "KickClutch".to_owned(),
                                author_rgb: [83, 252, 24],
                                badges: vec![ChatBadge::Vip],
                                body: "Kick chat merged right alongside Twitch & YT!".to_owned(),
                            });
                            self.push_chat_message(UnifiedChatMessage {
                                platform: ChatPlatform::TikTok,
                                author: "NovaTT".to_owned(),
                                author_rgb: [254, 44, 85],
                                badges: Vec::new(),
                                body: "Watching from TikTok Live, zero lag!".to_owned(),
                            });
                            toast_msg =
                                Some("Added sample Twitch + YT + Kick + TikTok chat".to_owned());
                        }
                            });
                    }
                    SettingsTab::HotkeysStorage => {
                        let mut hk_on = self.hotkeys.is_enabled();
                        if ui
                            .checkbox(
                                &mut hk_on,
                                "Enable Global In-Game Hotkeys (works even while tabbed into fullscreen games)",
                            )
                            .changed()
                        {
                            self.hotkeys.set_enabled(hk_on);
                            toast_msg = Some(if hk_on {
                                "Global in-game hotkeys enabled".to_owned()
                            } else {
                                "Global in-game hotkeys paused".to_owned()
                            });
                        }
                        if ui
                            .checkbox(
                                &mut self.reduced_motion,
                                "Reduced Motion (snap UI transitions immediately; auto-detects Windows Animation settings)",
                            )
                            .changed()
                        {
                            toast_msg = Some(if self.reduced_motion {
                                "Reduced Motion enabled (instant snaps)".to_owned()
                            } else {
                                "Smooth spring transitions enabled".to_owned()
                            });
                        }
                        ui.add_space(6.0);
                        egui::Frame::new()
                            .fill(theme::ELEVATED)
                            .stroke(Stroke::new(1.0, theme::LINE))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                for &(keys, desc) in HOTKEY_BINDINGS {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(format!("{keys:<24}"))
                                                .monospace()
                                                .strong()
                                                .size(11.5)
                                                .color(theme::ACCENT),
                                        );
                                        ui.label(RichText::new(desc).size(12.0).color(theme::INK));
                                    });
                                }
                            });

                        ui.add_space(10.0);
                        ui.label(
                            RichText::new("PROFILE & STORAGE (D: DRIVE)")
                                .strong()
                                .size(11.0)
                                .color(theme::MUTED),
                        );
                        ui.label(
                            RichText::new(format!(
                                "Config: {}\nRecordings: {}",
                                StudioConfig::default_path().display(),
                                self.recordings_dir.display()
                            ))
                            .monospace()
                            .size(11.0)
                            .color(theme::MUTED),
                        );
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui.button("Save Profile Now").clicked() {
                                match self.save_studio_config() {
                                    Ok(()) => {
                                        toast_msg =
                                            Some("Saved studio profile to D: drive".to_owned());
                                    }
                                    Err(err) => {
                                        toast_msg = Some(format!("Save error: {err}"));
                                    }
                                }
                            }
                            if ui.button("Open Recordings Folder").clicked() {
                                let _ = std::process::Command::new("explorer")
                                    .arg(&self.recordings_dir)
                                    .spawn();
                            }
                        });
                    }
                }
            });

        if let Some(msg) = toast_msg {
            self.toast(msg);
        }
        self.show_settings_modal = open;
    }

    /// Clean popup confirmation dialog explaining TikFinity external performance impact before connecting.
    fn draw_tikfinity_confirm_modal(&mut self, ctx: &egui::Context) {
        if !self.show_tikfinity_confirm_modal {
            return;
        }

        let mut confirm = false;
        let mut cancel = ctx.input(|i| i.key_pressed(egui::Key::Escape));

        egui::Window::new("TikTok Live — Performance Notice")
            .order(egui::Order::Tooltip)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .fixed_size(egui::vec2(430.0, 180.0))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    icons::draw_chat_platform_logo(ui, ChatPlatform::TikTok, 20.0);
                    ui.label(
                        RichText::new("External TikFinity Relay Required")
                            .strong()
                            .size(13.5)
                            .color(theme::WARN),
                    );
                });
                ui.add_space(6.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "TikTok does not offer a public chat API, so VantaCast connects to TikFinity running locally (~150–300 MB RAM, ~1% CPU).\n\nFor ~0 ms in-game input delay: keep TikFinity minimized to the tray with Hardware Acceleration OFF and TikFinity overlays disabled.",
                        )
                        .size(12.0)
                        .color(theme::INK),
                    )
                    .wrap(),
                );
                ui.add_space(12.0);
                ui.separator();
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Confirm & Connect")
                                        .strong()
                                        .color(theme::INK_ON_WHITE),
                                )
                                .fill(theme::ACCENT),
                            )
                            .clicked()
                        {
                            confirm = true;
                        }
                        if ui.button("Cancel").clicked() {
                            cancel = true;
                        }
                    });
                });
            });

        if confirm {
            self.show_tikfinity_confirm_modal = false;
            if self.tiktok_bridge_draft.trim().is_empty() {
                self.tiktok_bridge_draft = DEFAULT_TIKFINITY_WS_URL.to_owned();
            }
            match self
                .chat_manager
                .connect_tiktok_relay(&self.tiktok_bridge_draft)
            {
                Ok(()) => self.toast("Linking to TikFinity on local WebSocket..."),
                Err(err) => self.toast(err.to_string()),
            }
        } else if cancel {
            self.show_tikfinity_confirm_modal = false;
        }
    }

    /// Renders one interactive studio canvas (`16:9` Twitch/Main or `9:16` TikTok) inside `canvas_rect`
    /// with crisp platform header, click-to-select active screen, drag-to-move, selection border,
    /// and center-wrapped idle hint clipped safely inside the box.
    #[allow(clippy::too_many_arguments)]
    fn draw_canvas_surface(
        &mut self,
        ui: &mut egui::Ui,
        target: CanvasTarget,
        tex_id: TextureId,
        header_rect: Rect,
        canvas_rect: Rect,
        show_header: bool,
    ) {
        let is_active = self.active_canvas == target;
        let accent = match target {
            CanvasTarget::Landscape => theme::TWITCH,
            CanvasTarget::Vertical => theme::TIKTOK,
        };
        let dim = self.canvas_dimensions(target);

        if show_header {
            let hdr_resp = ui.interact(
                header_rect,
                ui.scope_id().with(("canvas_hdr", target)),
                egui::Sense::click(),
            );
            if hdr_resp.clicked() {
                self.active_canvas = target;
            }
            let p = ui.painter();
            let hdr_fill = if is_active {
                Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 26)
            } else {
                theme::SURFACE
            };
            let hdr_border = if is_active { accent } else { theme::LINE };
            p.rect_filled(header_rect, CornerRadius::same(5), hdr_fill);
            p.rect_stroke(
                header_rect,
                CornerRadius::same(5),
                Stroke::new(1.0, hdr_border),
                StrokeKind::Inside,
            );

            let title = match target {
                CanvasTarget::Landscape => "TWITCH / MAIN · 16:9",
                CanvasTarget::Vertical => "TIKTOK · 9:16",
            };
            let clipped_hdr = p.with_clip_rect(header_rect.shrink2(egui::vec2(8.0, 0.0)));
            clipped_hdr.text(
                Pos2::new(header_rect.left() + 8.0, header_rect.center().y),
                egui::Align2::LEFT_CENTER,
                title,
                egui::FontId::monospace(10.5),
                if is_active { accent } else { theme::INK },
            );
            if header_rect.width() >= 210.0 {
                clipped_hdr.text(
                    Pos2::new(header_rect.right() - 8.0, header_rect.center().y),
                    egui::Align2::RIGHT_CENTER,
                    format!("{}x{} · {}fps", dim[0], dim[1], self.output_fps),
                    egui::FontId::monospace(10.0),
                    theme::MUTED,
                );
            }
        }

        // Draw GPU-composited output texture
        ui.painter().image(
            tex_id,
            canvas_rect,
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
        ui.painter().rect_stroke(
            canvas_rect,
            2.0,
            Stroke::new(
                if is_active && show_header { 1.5 } else { 1.0 },
                if is_active && show_header {
                    accent
                } else {
                    theme::LINE
                },
            ),
            StrokeKind::Outside,
        );

        // Interactive click-to-select, free-roam drag-to-move, AND 8-handle free-form reshape!
        let canvas_resp = ui.interact(
            canvas_rect,
            ui.scope_id().with(("gpu_canvas", target)),
            egui::Sense::click_and_drag(),
        );

        // Compute current selected unlocked layer's screen rect on this canvas for 8-handle hit-testing
        let selected_unlocked_rect: Option<Rect> = if is_active
            && let Some(sel_id) = self.selected_layer_id
            && let Some(scene) = self.scenes.get(self.active_scene)
            && let Some(layer) = scene
                .layers
                .iter()
                .find(|l| l.id == sel_id && l.visible_for(target) && !l.locked)
        {
            let t = layer.transform_for(target);
            Some(Rect::from_min_size(
                Pos2::new(
                    canvas_rect.left() + t.x * canvas_rect.width(),
                    canvas_rect.top() + t.y * canvas_rect.height(),
                ),
                egui::vec2(t.width * canvas_rect.width(), t.height * canvas_rect.height()),
            ))
        } else {
            None
        };

        let hit_test_handle = |pos: Pos2, r: Rect| -> CanvasDragMode {
            let tol = 11.0f32;
            let handles: [(Pos2, CanvasDragMode); 8] = [
                (r.left_top(), CanvasDragMode::TopLeft),
                (Pos2::new(r.center().x, r.top()), CanvasDragMode::Top),
                (r.right_top(), CanvasDragMode::TopRight),
                (Pos2::new(r.right(), r.center().y), CanvasDragMode::Right),
                (r.right_bottom(), CanvasDragMode::BottomRight),
                (Pos2::new(r.center().x, r.bottom()), CanvasDragMode::Bottom),
                (r.left_bottom(), CanvasDragMode::BottomLeft),
                (Pos2::new(r.left(), r.center().y), CanvasDragMode::Left),
            ];
            for (hp, mode) in handles {
                if (pos.x - hp.x).abs() <= tol && (pos.y - hp.y).abs() <= tol {
                    return mode;
                }
            }
            if r.contains(pos) {
                CanvasDragMode::Move
            } else {
                CanvasDragMode::None
            }
        };

        // Live OS resize/grab cursor feedback when hovering handles
        if let Some(hover_pos) = canvas_resp.hover_pos()
            && let Some(sr) = selected_unlocked_rect
        {
            let hover_mode = if self.dragging_layer {
                self.canvas_drag_mode
            } else {
                hit_test_handle(hover_pos, sr)
            };
            let cursor = match hover_mode {
                CanvasDragMode::TopLeft | CanvasDragMode::BottomRight => {
                    Some(egui::CursorIcon::ResizeNwSe)
                }
                CanvasDragMode::TopRight | CanvasDragMode::BottomLeft => {
                    Some(egui::CursorIcon::ResizeNeSw)
                }
                CanvasDragMode::Left | CanvasDragMode::Right => {
                    Some(egui::CursorIcon::ResizeHorizontal)
                }
                CanvasDragMode::Top | CanvasDragMode::Bottom => {
                    Some(egui::CursorIcon::ResizeVertical)
                }
                CanvasDragMode::Move if self.dragging_layer => Some(egui::CursorIcon::Grabbing),
                CanvasDragMode::Move => Some(egui::CursorIcon::Grab),
                CanvasDragMode::None => None,
            };
            if let Some(icon) = cursor {
                ui.ctx().set_cursor_icon(icon);
            }
        }

        if canvas_resp.clicked()
            && let Some(pos) = canvas_resp.interact_pointer_pos()
        {
            self.active_canvas = target;
            let nx = (pos.x - canvas_rect.left()) / canvas_rect.width().max(1.0);
            let ny = (pos.y - canvas_rect.top()) / canvas_rect.height().max(1.0);
            if let Some(scene) = self.scenes.get(self.active_scene)
                && let Some(hit_idx) = scene.topmost_layer_at_for(nx, ny, target)
            {
                self.selected_layer_id = Some(scene.layers[hit_idx].id);
            }
        }

        if canvas_resp.drag_started()
            && let Some(pos) = canvas_resp.interact_pointer_pos()
        {
            self.active_canvas = target;
            // First check if pointer grabbed any of the 8 reshape handles of the selected layer
            let handle_mode = selected_unlocked_rect
                .map(|sr| hit_test_handle(pos, sr))
                .unwrap_or(CanvasDragMode::None);
            if handle_mode != CanvasDragMode::None && handle_mode != CanvasDragMode::Move {
                if let Some(sr) = selected_unlocked_rect {
                    self.canvas_drag_aspect = (sr.width() / sr.height().max(1.0)).clamp(0.1, 10.0);
                }
                if let Some(sel_id) = self.selected_layer_id
                    && let Some(scene) = self.scenes.get(self.active_scene)
                    && let Some(layer) = scene.layers.iter().find(|l| l.id == sel_id)
                {
                    self.canvas_drag_start_transform = Some(layer.transform_for(target));
                }
                self.canvas_drag_mode = handle_mode;
                self.dragging_layer = true;
            } else {
                let nx = (pos.x - canvas_rect.left()) / canvas_rect.width().max(1.0);
                let ny = (pos.y - canvas_rect.top()) / canvas_rect.height().max(1.0);
                if let Some(scene) = self.scenes.get(self.active_scene)
                    && let Some(hit_idx) = scene.topmost_draggable_layer_at_for(nx, ny, target)
                {
                    self.selected_layer_id = Some(scene.layers[hit_idx].id);
                    self.canvas_drag_start_transform =
                        Some(scene.layers[hit_idx].transform_for(target));
                    self.canvas_drag_mode = CanvasDragMode::Move;
                    self.dragging_layer = true;
                } else if let Some(scene) = self.scenes.get(self.active_scene)
                    && let Some(hit_idx) = scene.topmost_layer_at_for(nx, ny, target)
                    && scene.layers[hit_idx].locked
                {
                    // Apple 1304148941 elastic rejection bounce when attempting to drag a locked source
                    self.selected_layer_id = Some(scene.layers[hit_idx].id);
                    self.locked_reject_spring.kick(14.0, self.reduced_motion);
                    self.toast("Source is locked — click Unlock to move or reshape");
                }
            }
        }

        // Apple 1501999678 direct-manipulation cancellation: Escape restores starting transform
        if self.dragging_layer
            && self.active_canvas == target
            && ui.input(|i| i.key_pressed(egui::Key::Escape))
        {
            if let (Some(orig), Some(sel_id)) =
                (self.canvas_drag_start_transform.take(), self.selected_layer_id)
                && let Some(scene) = self.scenes.get_mut(self.active_scene)
                && let Some(layer) = scene.layers.iter_mut().find(|l| l.id == sel_id)
            {
                *layer.transform_mut_for(target) = orig;
                self.canvas_dirty = true;
            }
            self.dragging_layer = false;
            self.canvas_drag_mode = CanvasDragMode::None;
            self.toast("Cancelled move — restored previous position");
        }

        if canvas_resp.dragged()
            && self.dragging_layer
            && self.active_canvas == target
            && let Some(sel_id) = self.selected_layer_id
            && let Some(scene) = self.scenes.get_mut(self.active_scene)
            && let Some(layer) = scene
                .layers
                .iter_mut()
                .find(|l| l.id == sel_id && !l.locked)
        {
            let delta = canvas_resp.drag_delta();
            let dx = delta.x / canvas_rect.width().max(1.0);
            let dy = delta.y / canvas_rect.height().max(1.0);
            let hold_shift = ui.input(|i| i.modifiers.shift);
            let min_sz = 0.03f32;
            let t = layer.transform_mut_for(target);
            let right = t.x + t.width;
            let bottom = t.y + t.height;

            match self.canvas_drag_mode {
                CanvasDragMode::Move => {
                    t.translate(dx, dy);
                }
                CanvasDragMode::Right => {
                    t.width = (t.width + dx).clamp(min_sz, 2.0);
                    t.fit_mode = LayerFitMode::Stretch;
                }
                CanvasDragMode::Left => {
                    let new_x = (t.x + dx).clamp(-0.95, right - min_sz);
                    t.width = (right - new_x).clamp(min_sz, 2.0);
                    t.x = right - t.width;
                    t.fit_mode = LayerFitMode::Stretch;
                }
                CanvasDragMode::Bottom => {
                    t.height = (t.height + dy).clamp(min_sz, 2.0);
                    t.fit_mode = LayerFitMode::Stretch;
                }
                CanvasDragMode::Top => {
                    let new_y = (t.y + dy).clamp(-0.95, bottom - min_sz);
                    t.height = (bottom - new_y).clamp(min_sz, 2.0);
                    t.y = bottom - t.height;
                    t.fit_mode = LayerFitMode::Stretch;
                }
                CanvasDragMode::BottomRight => {
                    let new_w = (t.width + dx).clamp(min_sz, 2.0);
                    let new_h = if hold_shift {
                        let canvas_asp = canvas_rect.width() / canvas_rect.height().max(1.0);
                        (new_w * canvas_asp / self.canvas_drag_aspect).clamp(min_sz, 2.0)
                    } else {
                        (t.height + dy).clamp(min_sz, 2.0)
                    };
                    t.width = new_w;
                    t.height = new_h;
                    if !hold_shift {
                        t.fit_mode = LayerFitMode::Stretch;
                    }
                }
                CanvasDragMode::TopRight => {
                    let new_w = (t.width + dx).clamp(min_sz, 2.0);
                    let new_y = (t.y + dy).clamp(-0.95, bottom - min_sz);
                    let new_h = if hold_shift {
                        let canvas_asp = canvas_rect.width() / canvas_rect.height().max(1.0);
                        (new_w * canvas_asp / self.canvas_drag_aspect).clamp(min_sz, 2.0)
                    } else {
                        (bottom - new_y).clamp(min_sz, 2.0)
                    };
                    t.width = new_w;
                    t.height = new_h;
                    t.y = bottom - t.height;
                    if !hold_shift {
                        t.fit_mode = LayerFitMode::Stretch;
                    }
                }
                CanvasDragMode::BottomLeft => {
                    let new_x = (t.x + dx).clamp(-0.95, right - min_sz);
                    let new_w = (right - new_x).clamp(min_sz, 2.0);
                    let new_h = if hold_shift {
                        let canvas_asp = canvas_rect.width() / canvas_rect.height().max(1.0);
                        (new_w * canvas_asp / self.canvas_drag_aspect).clamp(min_sz, 2.0)
                    } else {
                        (t.height + dy).clamp(min_sz, 2.0)
                    };
                    t.width = new_w;
                    t.x = right - t.width;
                    t.height = new_h;
                    if !hold_shift {
                        t.fit_mode = LayerFitMode::Stretch;
                    }
                }
                CanvasDragMode::TopLeft => {
                    let new_x = (t.x + dx).clamp(-0.95, right - min_sz);
                    let new_w = (right - new_x).clamp(min_sz, 2.0);
                    let new_y = (t.y + dy).clamp(-0.95, bottom - min_sz);
                    let new_h = if hold_shift {
                        let canvas_asp = canvas_rect.width() / canvas_rect.height().max(1.0);
                        (new_w * canvas_asp / self.canvas_drag_aspect).clamp(min_sz, 2.0)
                    } else {
                        (bottom - new_y).clamp(min_sz, 2.0)
                    };
                    t.width = new_w;
                    t.x = right - t.width;
                    t.height = new_h;
                    t.y = bottom - t.height;
                    if !hold_shift {
                        t.fit_mode = LayerFitMode::Stretch;
                    }
                }
                CanvasDragMode::None => {}
            }
            self.canvas_dirty = true;
        }

        if canvas_resp.drag_stopped() && self.dragging_layer {
            self.dragging_layer = false;
            self.canvas_drag_mode = CanvasDragMode::None;
            self.canvas_drag_start_transform = None;
            let _ = self.save_studio_config();
        }

        // Keyboard arrow nudge alternative when canvas is active & no modal/text input has focus (AI.md Accessibility)
        let modal_open = self.show_add_source_modal
            || self.show_settings_modal
            || self.show_go_live_modal
            || self.show_fast_connect_popover
            || self.show_output_popover
            || self.show_framing_popover
            || self.show_hud_popover
            || self.show_tikfinity_confirm_modal;
        if is_active && !modal_open && !ui.ctx().egui_wants_keyboard_input() {
            let (nx_step, ny_step) = ui.input(|i| {
                let step = if i.modifiers.shift { 0.0025 } else { 0.01 };
                let mut dx = 0.0f32;
                let mut dy = 0.0f32;
                if i.key_pressed(egui::Key::ArrowLeft) {
                    dx -= step;
                }
                if i.key_pressed(egui::Key::ArrowRight) {
                    dx += step;
                }
                if i.key_pressed(egui::Key::ArrowUp) {
                    dy -= step;
                }
                if i.key_pressed(egui::Key::ArrowDown) {
                    dy += step;
                }
                (dx, dy)
            });
            if (nx_step != 0.0 || ny_step != 0.0)
                && let Some(sel_id) = self.selected_layer_id
                && let Some(scene) = self.scenes.get_mut(self.active_scene)
                && let Some(layer) = scene.layers.iter_mut().find(|l| l.id == sel_id)
            {
                if layer.locked {
                    self.locked_reject_spring.kick(14.0, self.reduced_motion);
                    self.toast("Source is locked — click Unlock to nudge");
                } else {
                    layer.transform_mut_for(target).translate(nx_step, ny_step);
                    self.canvas_dirty = true;
                    let _ = self.save_studio_config();
                }
            }
        }

        // Draw crisp Apple 1501999678 monochrome selection frame + curved corner L-brackets + 4 edge pills
        if is_active
            && let Some(sel_id) = self.selected_layer_id
            && let Some(scene) = self.scenes.get(self.active_scene)
            && let Some(layer) = scene
                .layers
                .iter()
                .find(|l| l.id == sel_id && l.visible_for(target))
        {
            let t = layer.transform_for(target);
            let bounce_dx = if layer.locked {
                self.locked_reject_spring.value * 4.5
            } else {
                0.0
            };
            let raw_r = Rect::from_min_size(
                Pos2::new(
                    canvas_rect.left() + t.x * canvas_rect.width() + bounce_dx,
                    canvas_rect.top() + t.y * canvas_rect.height(),
                ),
                egui::vec2(t.width * canvas_rect.width(), t.height * canvas_rect.height()),
            );
            let r = raw_r.intersect(canvas_rect);
            if r.width() > 2.0 && r.height() > 2.0 {
                let col = if layer.locked {
                    theme::WARN
                } else {
                    theme::ACCENT
                };
                let p = ui.painter();
                p.rect_stroke(
                    r,
                    4.0,
                    Stroke::new(1.25, Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), 210)),
                    StrokeKind::Inside,
                );
                if !layer.locked {
                    // 4 Apple-style curved L-bracket corner resize grips (1501999678)
                    let arm = (r.width().min(r.height()) * 0.14).clamp(8.0, 16.0);
                    let grip_stroke = Stroke::new(2.6, col);
                    let shadow_stroke = Stroke::new(4.2, Color32::from_rgba_unmultiplied(0, 0, 0, 170));
                    let corners: [[Pos2; 3]; 4] = [
                        [
                            Pos2::new(r.left(), r.top() + arm),
                            r.left_top(),
                            Pos2::new(r.left() + arm, r.top()),
                        ],
                        [
                            Pos2::new(r.right() - arm, r.top()),
                            r.right_top(),
                            Pos2::new(r.right(), r.top() + arm),
                        ],
                        [
                            Pos2::new(r.right(), r.bottom() - arm),
                            r.right_bottom(),
                            Pos2::new(r.right() - arm, r.bottom()),
                        ],
                        [
                            Pos2::new(r.left() + arm, r.bottom()),
                            r.left_bottom(),
                            Pos2::new(r.left(), r.bottom() - arm),
                        ],
                    ];
                    for pts in corners {
                        p.line(pts.to_vec(), shadow_stroke);
                        p.line(pts.to_vec(), grip_stroke);
                    }
                    // 4 sleek edge pill grips for independent width/height reshaping
                    let edge_pills = [
                        Rect::from_center_size(Pos2::new(r.center().x, r.top()), egui::vec2(18.0, 4.5)),
                        Rect::from_center_size(Pos2::new(r.center().x, r.bottom()), egui::vec2(18.0, 4.5)),
                        Rect::from_center_size(Pos2::new(r.left(), r.center().y), egui::vec2(4.5, 18.0)),
                        Rect::from_center_size(Pos2::new(r.right(), r.center().y), egui::vec2(4.5, 18.0)),
                    ];
                    for pill in edge_pills {
                        p.rect_filled(pill, CornerRadius::same(3), col);
                        p.rect_stroke(
                            pill,
                            CornerRadius::same(3),
                            Stroke::new(1.0, theme::BG_DEEP),
                            StrokeKind::Outside,
                        );
                    }

                    // Live floating dimension badge during active drag/reshape
                    if self.dragging_layer {
                        let px_w = (t.width * dim[0] as f32).round() as i32;
                        let px_h = (t.height * dim[1] as f32).round() as i32;
                        let badge_txt = format!("{px_w} x {px_h}");
                        let badge_rect = Rect::from_center_size(
                            Pos2::new(
                                r.center().x.clamp(canvas_rect.left() + 56.0, canvas_rect.right() - 56.0),
                                (r.top() + 18.0).clamp(canvas_rect.top() + 14.0, canvas_rect.bottom() - 14.0),
                            ),
                            egui::vec2(96.0, 22.0),
                        );
                        p.rect_filled(
                            badge_rect,
                            CornerRadius::same(7),
                            Color32::from_rgba_unmultiplied(11, 11, 13, 235),
                        );
                        p.rect_stroke(
                            badge_rect,
                            CornerRadius::same(7),
                            Stroke::new(1.0, theme::LINE_STRONG),
                            StrokeKind::Inside,
                        );
                        p.text(
                            badge_rect.center(),
                            egui::Align2::CENTER_CENTER,
                            badge_txt,
                            egui::FontId::monospace(10.5),
                            theme::INK,
                        );
                    }
                }
            }
        }

        // Hint overlay when idle — strictly clipped and center-wrapped inside canvas_rect
        if !self.capturing_enabled && canvas_rect.width() > 64.0 {
            let wrap_w = layout::compute_canvas_idle_wrap_width(canvas_rect.width());
            let clipped = ui.painter().with_clip_rect(canvas_rect.shrink(4.0));

            let mut title_job = egui::text::LayoutJob::simple(
                match target {
                    CanvasTarget::Landscape => "16:9 Screen Idle".to_owned(),
                    CanvasTarget::Vertical => "9:16 TikTok Idle".to_owned(),
                },
                egui::FontId::proportional(13.0),
                Color32::from_rgba_unmultiplied(theme::INK.r(), theme::INK.g(), theme::INK.b(), 215),
                wrap_w,
            );
            title_job.halign = egui::Align::Center;
            let title_galley = ui.painter().layout_job(title_job);

            let mut sub_job = egui::text::LayoutJob::simple(
                "Start Capture or click Frame & Crop".to_owned(),
                egui::FontId::proportional(11.0),
                theme::MUTED,
                wrap_w,
            );
            sub_job.halign = egui::Align::Center;
            let sub_galley = ui.painter().layout_job(sub_job);

            let gap_y = 4.0;
            let title_h = title_galley.size().y;
            let total_h = title_h + gap_y + sub_galley.size().y;
            let top_y = canvas_rect.center().y - total_h * 0.5;
            clipped.galley(Pos2::new(canvas_rect.center().x, top_y), title_galley, theme::INK);
            clipped.galley(
                Pos2::new(canvas_rect.center().x, top_y + title_h + gap_y),
                sub_galley,
                theme::MUTED,
            );
        }
    }

    /// Output Resolution & FPS popover adapted from 21ar/open-ui Edits `1125356806`.
    fn draw_output_popover(&mut self, ctx: &egui::Context) {
        let anim_t = self.output_popover_spring.value.clamp(0.0, 1.0);
        if !self.show_output_popover && anim_t <= 0.01 {
            return;
        }
        let interactive = self.show_output_popover;
        if interactive && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.show_output_popover = false;
            self.output_popover_spring.set_target(0.0, self.reduced_motion);
            return;
        }

        let vp = ctx.content_rect();
        let mut dismiss = false;
        egui::Area::new(egui::Id::unique("output_popover_scrim"))
            .order(egui::Order::Middle)
            .fixed_pos(vp.min)
            .interactable(interactive)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(vp.size(), egui::Sense::click());
                ui.painter().rect_filled(
                    rect,
                    0.0,
                    Color32::from_rgba_unmultiplied(0, 0, 0, (110.0 * anim_t) as u8),
                );
                if interactive && resp.clicked() {
                    dismiss = true;
                }
            });

        if dismiss {
            self.show_output_popover = false;
            self.output_popover_spring.set_target(0.0, self.reduced_motion);
            return;
        }

        let pop_w = 340.0f32.min(vp.width() - 24.0);
        let slide_y = if self.reduced_motion {
            0.0
        } else {
            (1.0 - anim_t) * -10.0
        };
        let pos_x = self
            .output_popover_anchor
            .x
            .clamp(vp.left() + 12.0, (vp.right() - pop_w - 12.0).max(vp.left() + 12.0));
        let pos_y = (self.output_popover_anchor.y + slide_y).max(vp.top() + 8.0);

        egui::Area::new(egui::Id::unique("output_resolution_popover"))
            .order(egui::Order::Foreground)
            .fixed_pos(Pos2::new(pos_x, pos_y))
            .interactable(interactive)
            .show(ctx, |ui| {
                ui.multiply_opacity(anim_t);
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .stroke(Stroke::new(1.0, theme::LINE))
                    .corner_radius(CornerRadius::same(10))
                    .shadow(egui::Shadow {
                        offset: [0, 10],
                        blur: 24,
                        spread: 1,
                        color: Color32::from_rgba_unmultiplied(0, 0, 0, (140.0 * anim_t) as u8),
                    })
                    .inner_margin(egui::Margin::same(14))
                    .show(ui, |ui| {
                        ui.set_width(pop_w - 28.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Output Resolution & FPS")
                                    .strong()
                                    .size(13.5)
                                    .color(theme::INK),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button("Done").clicked() {
                                        self.show_output_popover = false;
                                        self.output_popover_spring
                                            .set_target(0.0, self.reduced_motion);
                                    }
                                },
                            );
                        });
                        ui.add_space(8.0);

                        let locked_out = self.is_streaming() || self.recording_session.is_some();
                        if locked_out {
                            ui.label(
                                RichText::new("Stop active Stream or Recording to change resolution.")
                                    .size(11.0)
                                    .color(theme::WARN),
                            );
                            ui.add_space(4.0);
                        }

                        ui.add_enabled_ui(!locked_out, |ui| {
                            let ldim = self.landscape_res.dimensions();
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("STREAM OUTPUT RESOLUTION")
                                        .strong()
                                        .size(10.5)
                                        .color(theme::TWITCH),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(format!("{}x{}", ldim[0], ldim[1]))
                                                .monospace()
                                                .strong()
                                                .size(11.0)
                                                .color(theme::ACCENT),
                                        );
                                    },
                                );
                            });
                            ui.add_space(4.0);
                            // Standard + 4:3 presets
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(5.0, 5.0);
                                for &(lbl, preset) in &[
                                    ("1920x1080", LandscapeResolution::P1080),
                                    ("2560x1440", LandscapeResolution::P1440),
                                    ("1664x936", LandscapeResolution::P936),
                                    ("1600x900", LandscapeResolution::P900),
                                    ("1280x720", LandscapeResolution::P720),
                                    ("1440x1080 (4:3)", LandscapeResolution::P1440x1080),
                                ] {
                                    let sel = self.landscape_res == preset;
                                    if ui.selectable_label(sel, lbl).clicked() {
                                        self.set_landscape_resolution(preset);
                                    }
                                }
                            });
                            ui.add_space(5.0);
                            // Custom W x H input so user is NEVER locked to fixed presets!
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Custom:")
                                        .size(11.0)
                                        .color(theme::MUTED),
                                );
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.custom_res_w_draft)
                                        .desired_width(54.0)
                                        .hint_text("1920"),
                                );
                                ui.label(RichText::new("x").size(11.0).color(theme::MUTED));
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.custom_res_h_draft)
                                        .desired_width(54.0)
                                        .hint_text("1080"),
                                );
                                if ui.small_button("Apply").clicked() {
                                    if let (Ok(w), Ok(h)) = (
                                        self.custom_res_w_draft.trim().parse::<u32>(),
                                        self.custom_res_h_draft.trim().parse::<u32>(),
                                    ) {
                                        self.set_landscape_resolution(
                                            LandscapeResolution::custom(w, h),
                                        );
                                    } else {
                                        self.toast("Enter valid numbers like 1920 x 1080");
                                    }
                                }
                            });
                        });

                        // Stretched-Res (e.g. 1440x1080 4:3 to 1920x1080 16:9) 1-Click Fix — always available!
                        ui.add_space(6.0);
                        let is_stretched = self.active_scene_capture_is_stretched();
                        ui.horizontal(|ui| {
                            if ui
                                .selectable_label(
                                    is_stretched,
                                    "Stretch Game to Fill 16:9 (1440x1080 to 1920x1080)",
                                )
                                .on_hover_text(
                                    "Stretches 4:3 game/monitor capture cleanly to fill 1920x1080 with zero black bars and zero top/bottom HUD cropping",
                                )
                                .clicked()
                            {
                                if is_stretched {
                                    self.set_active_scene_capture_fit(LayerFitMode::Cover);
                                    self.toast("Capture scaling set to Fill (Crop)");
                                } else {
                                    self.set_active_scene_capture_fit(LayerFitMode::Stretch);
                                    self.toast(
                                        "Capture stretched cleanly to fill stream canvas (no crop, no black bars)",
                                    );
                                }
                            }
                        });

                        ui.add_enabled_ui(!locked_out, |ui| {

                            ui.add_space(10.0);
                            let vdim = self.vertical_res.dimensions();
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("9:16 TIKTOK VERTICAL")
                                        .strong()
                                        .size(10.5)
                                        .color(theme::TIKTOK),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(format!("{}x{}", vdim[0], vdim[1]))
                                                .monospace()
                                                .size(10.5)
                                                .color(theme::MUTED),
                                        );
                                    },
                                );
                            });
                            ui.add_space(3.0);
                            if let Some(idx) = widgets::segmented_control(
                                ui,
                                "out_vres_seg",
                                None,
                                &["1080p", "720p"],
                                self.vertical_res.index(),
                                self.output_vres_spring.value,
                                30.0,
                                144.0,
                            ) {
                                self.set_vertical_resolution(VerticalResolution::from_index(idx));
                            }

                            ui.add_space(10.0);
                            ui.label(
                                RichText::new("FRAME RATE")
                                    .strong()
                                    .size(10.5)
                                    .color(theme::MUTED),
                            );
                            ui.add_space(3.0);
                            if let Some(idx) = widgets::segmented_control(
                                ui,
                                "out_fps_seg",
                                None,
                                &["30 FPS", "60 FPS"],
                                if self.output_fps == 60 { 1 } else { 0 },
                                self.output_fps_spring.value,
                                30.0,
                                144.0,
                            ) {
                                self.set_output_fps(if idx == 1 { 60 } else { 30 });
                            }

                            ui.add_space(10.0);
                            ui.separator();
                            ui.add_space(8.0);
                            let est_mb = (self.stream_delay_secs as f32
                                * (self.stream_bitrate_kbps as f32 / 8.0))
                                / 1024.0;
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("STREAM DELAY (ANTI-SNIPE)")
                                        .strong()
                                        .size(10.5)
                                        .color(theme::MUTED),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let badge = if self.stream_delay_secs == 0 {
                                            "Off · Live".to_owned()
                                        } else {
                                            format!(
                                                "{}s · ~{:.0} MB RAM",
                                                self.stream_delay_secs,
                                                est_mb.max(1.0)
                                            )
                                        };
                                        ui.label(
                                            RichText::new(badge).monospace().size(10.5).color(
                                                if self.stream_delay_secs > 0 {
                                                    theme::ACCENT
                                                } else {
                                                    theme::MUTED
                                                },
                                            ),
                                        );
                                    },
                                );
                            });
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                for &(lbl, secs) in
                                    &[("Off", 0u32), ("15s", 15), ("30s", 30), ("60s", 60)]
                                {
                                    let sel = self.stream_delay_secs == secs;
                                    if ui.selectable_label(sel, lbl).clicked() {
                                        self.stream_delay_secs = secs;
                                        let _ = self.save_studio_config();
                                    }
                                }
                            });
                            ui.add_space(4.0);
                            let mut d_f = self.stream_delay_secs as f32;
                            let d_txt = if self.stream_delay_secs == 0 {
                                "Off".to_owned()
                            } else {
                                format!("{}s", self.stream_delay_secs)
                            };
                            if widgets::ruler_slider(
                                ui,
                                "Custom Delay",
                                &mut d_f,
                                0.0..=300.0,
                                0.0,
                                &d_txt,
                                theme::ACCENT,
                            ) {
                                self.stream_delay_secs = d_f.round() as u32;
                                let _ = self.save_studio_config();
                            }
                            ui.label(
                                RichText::new(
                                    "Queues compressed video in RAM — 0 ms game input lag.",
                                )
                                .size(10.0)
                                .color(theme::MUTED),
                            );
                            ui.add_space(6.0);
                            if ui
                                .checkbox(
                                    &mut self.auto_gaming_mode,
                                    "Auto-Pause UI Preview when Game is Focused (Max FPS)",
                                )
                                .changed()
                            {
                                let _ = self.save_studio_config();
                            }
                        });
                    });
            });
    }

    /// Precision Framing, Zoom, Pan & Crop sheet adapted from 21ar/open-ui Edits `1902100962`.
    /// Lets the user customize *exactly* what region of a source is shown on Twitch 16:9 vs TikTok 9:16.
    fn draw_framing_popover(&mut self, ctx: &egui::Context) {
        let anim_t = self.framing_popover_spring.value.clamp(0.0, 1.0);
        if !self.show_framing_popover && anim_t <= 0.01 {
            return;
        }
        let interactive = self.show_framing_popover;
        if interactive && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.show_framing_popover = false;
            self.framing_popover_spring.set_target(0.0, self.reduced_motion);
            return;
        }

        let vp = ctx.content_rect();
        let mut dismiss = false;
        egui::Area::new(egui::Id::unique("framing_popover_scrim"))
            .order(egui::Order::Middle)
            .fixed_pos(vp.min)
            .interactable(interactive)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(vp.size(), egui::Sense::click());
                ui.painter().rect_filled(
                    rect,
                    0.0,
                    Color32::from_rgba_unmultiplied(0, 0, 0, (90.0 * anim_t) as u8),
                );
                if interactive && resp.clicked() {
                    dismiss = true;
                }
            });

        if dismiss {
            self.show_framing_popover = false;
            self.framing_popover_spring.set_target(0.0, self.reduced_motion);
            return;
        }

        let Some(sel_id) = self.selected_layer_id else {
            self.show_framing_popover = false;
            self.framing_popover_spring.set_target(0.0, self.reduced_motion);
            return;
        };

        let pop_w = 360.0f32.min(vp.width() - 24.0);
        let slide_y = if self.reduced_motion {
            0.0
        } else {
            (1.0 - anim_t) * -10.0
        };
        let pos_x = self
            .framing_popover_anchor
            .x
            .clamp(vp.left() + 12.0, (vp.right() - pop_w - 12.0).max(vp.left() + 12.0));
        let pos_y = (self.framing_popover_anchor.y + slide_y)
            .clamp(vp.top() + 12.0, (vp.bottom() - 420.0).max(vp.top() + 12.0));

        let active_target = self.active_canvas;
        let accent = match active_target {
            CanvasTarget::Landscape => theme::ACCENT,
            CanvasTarget::Vertical => theme::TIKTOK,
        };

        egui::Area::new(egui::Id::unique("layer_framing_popover"))
            .order(egui::Order::Foreground)
            .fixed_pos(Pos2::new(pos_x, pos_y))
            .interactable(interactive)
            .show(ctx, |ui| {
                ui.multiply_opacity(anim_t);
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .stroke(Stroke::new(1.0, accent))
                    .corner_radius(CornerRadius::same(10))
                    .shadow(egui::Shadow {
                        offset: [0, 12],
                        blur: 28,
                        spread: 2,
                        color: Color32::from_rgba_unmultiplied(0, 0, 0, (150.0 * anim_t) as u8),
                    })
                    .inner_margin(egui::Margin::same(14))
                    .show(ui, |ui| {
                        ui.set_width(pop_w - 28.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "Frame & Crop · {}",
                                    active_target.label()
                                ))
                                .strong()
                                .size(13.5)
                                .color(theme::INK),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button("Done").clicked() {
                                        self.show_framing_popover = false;
                                        self.framing_popover_spring
                                            .set_target(0.0, self.reduced_motion);
                                    }
                                },
                            );
                        });
                        ui.add_space(4.0);

                        // Quick target switcher right inside the framing sheet
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Screen:").size(11.5).color(theme::MUTED));
                            if widgets::filter_pill(
                                ui,
                                "Twitch 16:9",
                                self.active_canvas == CanvasTarget::Landscape,
                                theme::TWITCH,
                            )
                            .clicked()
                            {
                                self.active_canvas = CanvasTarget::Landscape;
                            }
                            if widgets::filter_pill(
                                ui,
                                "TikTok 9:16",
                                self.active_canvas == CanvasTarget::Vertical,
                                theme::TIKTOK,
                            )
                            .clicked()
                            {
                                self.active_canvas = CanvasTarget::Vertical;
                            }
                        });
                        ui.add_space(8.0);

                        if let Some(scene) = self.scenes.get_mut(self.active_scene)
                            && let Some(layer) =
                                scene.layers.iter_mut().find(|l| l.id == sel_id)
                        {
                            let cur_target = self.active_canvas;
                            let fit_idx = layer.transform_for(cur_target).fit_mode.index();
                            if (self.framing_fit_spring.target - fit_idx as f32).abs() > 0.01 {
                                self.framing_fit_spring
                                    .set_target(fit_idx as f32, self.reduced_motion);
                            }

                            ui.label(
                                RichText::new("ASPECT FRAMING MODE")
                                    .strong()
                                    .size(10.5)
                                    .color(theme::MUTED),
                            );
                            ui.add_space(3.0);
                            if let Some(chosen) = widgets::segmented_control(
                                ui,
                                "framing_fit_seg",
                                None,
                                &["Fill (Crop)", "Fit (Full)", "Stretch"],
                                fit_idx,
                                self.framing_fit_spring.value,
                                30.0,
                                102.0,
                            ) {
                                layer.transform_mut_for(cur_target).fit_mode =
                                    LayerFitMode::from_index(chosen);
                                self.framing_fit_spring
                                    .set_target(chosen as f32, self.reduced_motion);
                                self.canvas_dirty = true;
                            }

                            ui.add_space(8.0);
                            let mut changed = false;
                            let t = layer.transform_mut_for(cur_target);

                            let zoom_txt = format!("{:.2}x", t.zoom);
                            changed |= widgets::ruler_slider(
                                ui,
                                "Zoom (double-click to reset)",
                                &mut t.zoom,
                                1.0..=3.0,
                                1.0,
                                &zoom_txt,
                                accent,
                            );
                            ui.add_space(4.0);

                            let pan_x_txt = format!("{:.0}%", t.pan_x * 100.0);
                            changed |= widgets::ruler_slider(
                                ui,
                                "Horizontal Focus (Pan X)",
                                &mut t.pan_x,
                                0.0..=1.0,
                                0.5,
                                &pan_x_txt,
                                accent,
                            );
                            ui.add_space(4.0);

                            let pan_y_txt = format!("{:.0}%", t.pan_y * 100.0);
                            changed |= widgets::ruler_slider(
                                ui,
                                "Vertical Focus (Pan Y)",
                                &mut t.pan_y,
                                0.0..=1.0,
                                0.5,
                                &pan_y_txt,
                                accent,
                            );
                            ui.add_space(6.0);
                            ui.separator();
                            ui.add_space(4.0);

                            let cl_txt = format!("{:.0}%", t.crop_left * 100.0);
                            changed |= widgets::ruler_slider(
                                ui,
                                "Crop Left",
                                &mut t.crop_left,
                                0.0..=0.45,
                                0.0,
                                &cl_txt,
                                theme::ACCENT,
                            );
                            let cr_txt = format!("{:.0}%", t.crop_right * 100.0);
                            changed |= widgets::ruler_slider(
                                ui,
                                "Crop Right",
                                &mut t.crop_right,
                                0.0..=0.45,
                                0.0,
                                &cr_txt,
                                theme::ACCENT,
                            );
                            let ct_txt = format!("{:.0}%", t.crop_top * 100.0);
                            changed |= widgets::ruler_slider(
                                ui,
                                "Crop Top",
                                &mut t.crop_top,
                                0.0..=0.45,
                                0.0,
                                &ct_txt,
                                theme::ACCENT,
                            );
                            let cb_txt = format!("{:.0}%", t.crop_bottom * 100.0);
                            changed |= widgets::ruler_slider(
                                ui,
                                "Crop Bottom",
                                &mut t.crop_bottom,
                                0.0..=0.45,
                                0.0,
                                &cb_txt,
                                theme::ACCENT,
                            );

                            if changed {
                                t.clamp_valid();
                                self.canvas_dirty = true;
                            }

                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                let vis = layer.visible_mut_for(cur_target);
                                if ui
                                    .checkbox(
                                        vis,
                                        format!("Show on {}", cur_target.short_label()),
                                    )
                                    .changed()
                                {
                                    self.canvas_dirty = true;
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.button("Reset Framing").clicked() {
                                            layer.transform_mut_for(cur_target).reset_framing();
                                            self.framing_fit_spring
                                                .set_target(0.0, self.reduced_motion);
                                            self.canvas_dirty = true;
                                        }
                                    },
                                );
                            });
                        }
                    });
            });
    }

    /// Anchored 1-click Fast Connect Channel popover (Quick Chat with zero auth code +
    /// direct Stream Key dashboard shortcuts + 1-click clipboard Paste).
    fn draw_fast_connect_popover(&mut self, ctx: &egui::Context) {
        let anim_t = self.fast_connect_spring.value.clamp(0.0, 1.0);
        if !self.show_fast_connect_popover && anim_t <= 0.01 {
            return;
        }
        let interactive = self.show_fast_connect_popover && !self.show_tikfinity_confirm_modal;
        if interactive && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.close_fast_connect();
            return;
        }

        let vp = ctx.content_rect();
        let mut dismiss = false;
        let can_dismiss_scrim = interactive && !self.fast_connect_just_opened;
        egui::Area::new(egui::Id::unique("fast_connect_scrim"))
            .order(egui::Order::Middle)
            .fixed_pos(vp.min)
            .interactable(can_dismiss_scrim)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(vp.size(), egui::Sense::click());
                ui.painter().rect_filled(
                    rect,
                    0.0,
                    Color32::from_rgba_unmultiplied(0, 0, 0, (120.0 * anim_t) as u8),
                );
                if can_dismiss_scrim && resp.clicked() {
                    dismiss = true;
                }
            });

        if dismiss {
            self.close_fast_connect();
            return;
        }

        let pop_w = 430.0f32.min(vp.width() - 24.0);
        let slide_y = if self.reduced_motion {
            0.0
        } else {
            (1.0 - anim_t) * -10.0
        };
        let pos_x = self
            .fast_connect_anchor
            .x
            .clamp(vp.left() + 12.0, (vp.right() - pop_w - 12.0).max(vp.left() + 12.0));
        let pos_y = (self.fast_connect_anchor.y + slide_y)
            .clamp(vp.top() + 10.0, (vp.bottom() - 440.0).max(vp.top() + 10.0));

        let mut toast_msg: Option<String> = None;
        let mut save_needed = false;
        let mut jump_to_settings: Option<SettingsTab> = None;

        egui::Area::new(egui::Id::unique("fast_connect_popover"))
            .order(egui::Order::Foreground)
            .fixed_pos(Pos2::new(pos_x, pos_y))
            .interactable(interactive)
            .show(ctx, |ui| {
                ui.multiply_opacity(anim_t);
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .stroke(Stroke::new(1.0, theme::TWITCH))
                    .corner_radius(CornerRadius::same(10))
                    .shadow(egui::Shadow {
                        offset: [0, 12],
                        blur: 28,
                        spread: 2,
                        color: Color32::from_rgba_unmultiplied(0, 0, 0, (150.0 * anim_t) as u8),
                    })
                    .inner_margin(egui::Margin::same(14))
                    .show(ui, |ui| {
                        let inner_w = pop_w - 28.0;
                        ui.set_width(inner_w);

                        // Header
                        ui.horizontal(|ui| {
                            icons::draw(ui, IconKind::Bolt, 15.0, theme::TWITCH);
                            ui.label(
                                RichText::new("Fast Connect Channels")
                                    .strong()
                                    .size(14.0)
                                    .color(theme::INK),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button("Close").clicked() {
                                        self.close_fast_connect();
                                    }
                                    if ui
                                        .small_button("Full Settings")
                                        .on_hover_text("Open full VantaCast Studio Settings")
                                        .clicked()
                                    {
                                        jump_to_settings = Some(match self.fast_connect_tab {
                                            FastConnectTab::QuickChat => SettingsTab::LiveChat,
                                            FastConnectTab::StreamKeys => SettingsTab::MultiStream,
                                        });
                                    }
                                },
                            );
                        });
                        ui.add_space(6.0);

                        // Spring segmented mode tabs: Quick Chat | Stream Keys
                        if let Some(idx) = widgets::segmented_control(
                            ui,
                            "fast_connect_tabs",
                            None,
                            &["Quick Chat (No Auth)", "Stream Keys (Go Live)"],
                            self.fast_connect_tab.index(),
                            self.fast_connect_tab_spring.value,
                            30.0,
                            (inner_w - 10.0) * 0.5,
                        ) {
                            self.fast_connect_tab = FastConnectTab::from_index(idx);
                            self.fast_connect_tab_spring
                                .set_target(idx as f32, self.reduced_motion);
                        }
                        ui.add_space(8.0);
                        ui.separator();
                        ui.add_space(6.0);

                        match self.fast_connect_tab {
                            FastConnectTab::QuickChat => {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(
                                            "Type your channel name and hit Enter — zero login or auth code needed to read Twitch, YouTube & Kick live chat.",
                                        )
                                        .size(11.0)
                                        .color(theme::MUTED),
                                    )
                                    .wrap(),
                                );
                                ui.add_space(8.0);

                                // 1. Twitch Instant Chat
                                let tw_status = self.chat_manager.twitch_status();
                                let tw_connected =
                                    !matches!(tw_status, PlatformConnectionState::Disconnected);
                                egui::Frame::new()
                                    .fill(theme::ELEVATED)
                                    .stroke(Stroke::new(
                                        1.0,
                                        if tw_connected {
                                            theme::TWITCH
                                        } else {
                                            theme::LINE
                                        },
                                    ))
                                    .corner_radius(CornerRadius::same(7))
                                    .inner_margin(egui::Margin::same(8))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            icons::draw_chat_platform_logo(
                                                ui,
                                                ChatPlatform::Twitch,
                                                18.0,
                                            );
                                            let tw_edit = ui.add_sized(
                                                egui::vec2((inner_w - 128.0).max(150.0), 28.0),
                                                egui::TextEdit::singleline(
                                                    &mut self.twitch_channel_draft,
                                                )
                                                .hint_text("Twitch channel (e.g. yourname)"),
                                            );
                                            if self.fast_connect_just_opened {
                                                tw_edit.request_focus();
                                                self.fast_connect_just_opened = false;
                                            }
                                            let hit_enter = tw_edit.lost_focus()
                                                && ctx.input(|i| i.key_pressed(egui::Key::Enter));
                                            if tw_connected && !hit_enter {
                                                if ui
                                                    .add_sized(
                                                        egui::vec2(82.0, 28.0),
                                                        egui::Button::new("Disconnect"),
                                                    )
                                                    .clicked()
                                                {
                                                    self.chat_manager.disconnect_twitch();
                                                    toast_msg =
                                                        Some("Disconnected Twitch chat".to_owned());
                                                }
                                            } else if ui
                                                .add_sized(
                                                    egui::vec2(82.0, 28.0),
                                                    egui::Button::new(
                                                        RichText::new("Connect")
                                                            .strong()
                                                            .color(Color32::WHITE),
                                                    )
                                                    .fill(theme::TWITCH),
                                                )
                                                .clicked()
                                                || hit_enter
                                            {
                                                match self.chat_manager.connect_twitch(
                                                    &self.twitch_channel_draft,
                                                    Some(&self.twitch_username_draft),
                                                    Some(&self.twitch_oauth_draft),
                                                ) {
                                                    Ok(()) => {
                                                        self.auto_connect_chat = true;
                                                        save_needed = true;
                                                        toast_msg = Some(
                                                            "Connected & saved Twitch live chat (auto-connects on launch)"
                                                                .to_owned(),
                                                        );
                                                    }
                                                    Err(e) => toast_msg = Some(e.to_string()),
                                                }
                                            }
                                        });
                                        ui.add_space(4.0);
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new("Reply login (optional):")
                                                    .size(10.5)
                                                    .color(theme::MUTED),
                                            );
                                            if ui
                                                .small_button("Get Twitch Auth")
                                                .on_hover_text(
                                                    "Opens twitchtokengenerator.com — select 'Bot Chat Token', copy Access Token, then click Paste Token",
                                                )
                                                .clicked()
                                            {
                                                match connect::open_url_in_browser(
                                                    connect::TWITCH_CHAT_OAUTH_URL,
                                                ) {
                                                    Ok(()) => {
                                                        toast_msg = Some(
                                                            "Opened Twitch Token Generator — select Bot Chat Token, copy Access Token & click Paste Token"
                                                                .to_owned(),
                                                        );
                                                    }
                                                    Err(e) => toast_msg = Some(e),
                                                }
                                            }
                                            if ui
                                                .small_button("Paste Token")
                                                .on_hover_text(
                                                    "Paste Access Token from clipboard & reconnect Twitch (auto-adds oauth: prefix)",
                                                )
                                                .clicked()
                                            {
                                                if let Some(tok) = connect::read_clipboard_text()
                                                    .and_then(|s| {
                                                        connect::normalize_twitch_oauth_token(&s)
                                                    })
                                                {
                                                    self.twitch_oauth_draft = tok;
                                                    self.auto_connect_chat = true;
                                                    save_needed = true;
                                                    if !self.twitch_channel_draft.trim().is_empty() {
                                                        if self.twitch_username_draft.trim().is_empty() {
                                                            self.twitch_username_draft =
                                                                self.twitch_channel_draft.clone();
                                                        }
                                                        let _ = self.chat_manager.connect_twitch(
                                                            &self.twitch_channel_draft,
                                                            Some(&self.twitch_username_draft),
                                                            Some(&self.twitch_oauth_draft),
                                                        );
                                                        toast_msg = Some(
                                                            "Saved Twitch token & auto-connected chat!"
                                                                .to_owned(),
                                                        );
                                                    } else {
                                                        self.trigger_twitch_login_resolve();
                                                        toast_msg = Some(
                                                            "Saved Twitch token — auto-detecting channel & connecting chat..."
                                                                .to_owned(),
                                                        );
                                                    }
                                                } else {
                                                    toast_msg = Some(
                                                        "Clipboard empty — click Get Twitch Auth first"
                                                            .to_owned(),
                                                    );
                                                }
                                            }
                                        });
                                    });

                                ui.add_space(6.0);

                                // 2. YouTube Instant Chat
                                let yt_connected = !matches!(
                                    self.chat_manager.youtube_status(),
                                    PlatformConnectionState::Disconnected
                                );
                                egui::Frame::new()
                                    .fill(theme::ELEVATED)
                                    .stroke(Stroke::new(
                                        1.0,
                                        if yt_connected {
                                            theme::YOUTUBE
                                        } else {
                                            theme::LINE
                                        },
                                    ))
                                    .corner_radius(CornerRadius::same(7))
                                    .inner_margin(egui::Margin::same(8))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            icons::draw_chat_platform_logo(
                                                ui,
                                                ChatPlatform::YouTube,
                                                18.0,
                                            );
                                            let yt_edit = ui.add_sized(
                                                egui::vec2((inner_w - 128.0).max(150.0), 28.0),
                                                egui::TextEdit::singleline(
                                                    &mut self.youtube_channel_draft,
                                                )
                                                .hint_text("YouTube @handle or live URL"),
                                            );
                                            let hit_enter = yt_edit.lost_focus()
                                                && ctx.input(|i| i.key_pressed(egui::Key::Enter));
                                            if yt_connected && !hit_enter {
                                                if ui
                                                    .add_sized(
                                                        egui::vec2(82.0, 28.0),
                                                        egui::Button::new("Disconnect"),
                                                    )
                                                    .clicked()
                                                {
                                                    self.chat_manager.disconnect_youtube();
                                                    toast_msg = Some(
                                                        "Disconnected YouTube chat".to_owned(),
                                                    );
                                                }
                                            } else if ui
                                                .add_sized(
                                                    egui::vec2(82.0, 28.0),
                                                    egui::Button::new("Connect"),
                                                )
                                                .clicked()
                                                || hit_enter
                                            {
                                                match self
                                                    .chat_manager
                                                    .connect_youtube(&self.youtube_channel_draft)
                                                {
                                                    Ok(()) => {
                                                        self.auto_connect_chat = true;
                                                        save_needed = true;
                                                        toast_msg = Some(
                                                            "Connected & saved YouTube live chat (auto-connects on launch)"
                                                                .to_owned(),
                                                        );
                                                    }
                                                    Err(e) => toast_msg = Some(e.to_string()),
                                                }
                                            }
                                        });
                                    });

                                ui.add_space(6.0);

                                // 3. Kick Instant Chat
                                let kk_connected = !matches!(
                                    self.chat_manager.kick_status(),
                                    PlatformConnectionState::Disconnected
                                );
                                egui::Frame::new()
                                    .fill(theme::ELEVATED)
                                    .stroke(Stroke::new(
                                        1.0,
                                        if kk_connected {
                                            theme::KICK
                                        } else {
                                            theme::LINE
                                        },
                                    ))
                                    .corner_radius(CornerRadius::same(7))
                                    .inner_margin(egui::Margin::same(8))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            icons::draw_chat_platform_logo(
                                                ui,
                                                ChatPlatform::Kick,
                                                18.0,
                                            );
                                            let kk_edit = ui.add_sized(
                                                egui::vec2((inner_w - 128.0).max(150.0), 28.0),
                                                egui::TextEdit::singleline(
                                                    &mut self.kick_channel_draft,
                                                )
                                                .hint_text("Kick channel (e.g. yourname)"),
                                            );
                                            let hit_enter = kk_edit.lost_focus()
                                                && ctx.input(|i| i.key_pressed(egui::Key::Enter));
                                            if kk_connected && !hit_enter {
                                                if ui
                                                    .add_sized(
                                                        egui::vec2(82.0, 28.0),
                                                        egui::Button::new("Disconnect"),
                                                    )
                                                    .clicked()
                                                {
                                                    self.chat_manager.disconnect_kick();
                                                    toast_msg =
                                                        Some("Disconnected Kick chat".to_owned());
                                                }
                                            } else if ui
                                                .add_sized(
                                                    egui::vec2(82.0, 28.0),
                                                    egui::Button::new("Connect"),
                                                )
                                                .clicked()
                                                || hit_enter
                                            {
                                                match self
                                                    .chat_manager
                                                    .connect_kick(&self.kick_channel_draft)
                                                {
                                                    Ok(()) => {
                                                        self.auto_connect_chat = true;
                                                        save_needed = true;
                                                        toast_msg = Some(
                                                            "Connected & saved Kick live chat (auto-connects on launch)"
                                                                .to_owned(),
                                                        );
                                                    }
                                                    Err(e) => toast_msg = Some(e.to_string()),
                                                }
                                            }
                                        });
                                    });

                                ui.add_space(6.0);

                                // 4. TikTok 1-Click TikFinity Relay
                                let tt_connected = !matches!(
                                    self.chat_manager.tiktok_status(),
                                    PlatformConnectionState::Disconnected
                                );
                                egui::Frame::new()
                                    .fill(theme::ELEVATED)
                                    .stroke(Stroke::new(
                                        1.0,
                                        if tt_connected {
                                            theme::TIKTOK
                                        } else {
                                            theme::LINE
                                        },
                                    ))
                                    .corner_radius(CornerRadius::same(7))
                                    .inner_margin(egui::Margin::same(8))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            icons::draw_chat_platform_logo(
                                                ui,
                                                ChatPlatform::TikTok,
                                                18.0,
                                            );
                                            ui.label(
                                                RichText::new("TikTok Live (TikFinity Relay)")
                                                    .size(12.0)
                                                    .color(theme::INK),
                                            );
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if tt_connected {
                                                        if ui
                                                            .add_sized(
                                                                egui::vec2(82.0, 26.0),
                                                                egui::Button::new("Disconnect"),
                                                            )
                                                            .clicked()
                                                        {
                                                            self.chat_manager.disconnect_tiktok();
                                                            toast_msg = Some(
                                                                "Disconnected TikTok relay"
                                                                    .to_owned(),
                                                            );
                                                        }
                                                    } else if ui
                                                        .add_sized(
                                                            egui::vec2(108.0, 26.0),
                                                            egui::Button::new("Connect TikTok"),
                                                        )
                                                        .clicked()
                                                    {
                                                        self.show_tikfinity_confirm_modal = true;
                                                    }
                                                },
                                            );
                                        });
                                    });
                            }
                            FastConnectTab::StreamKeys => {
                                self.fast_connect_just_opened = false;
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(
                                            "Click 'Get Key' to open your platform's Stream Key page, copy it, then click 'Paste Key'.",
                                        )
                                        .size(11.0)
                                        .color(theme::MUTED),
                                    )
                                    .wrap(),
                                );
                                ui.add_space(8.0);

                                let is_live = self.is_streaming();
                                let mut auto_chat_platforms: Vec<StreamPlatform> = Vec::new();
                                for target in self.stream_targets.iter_mut().take(4) {
                                    let has_key = !target.stream_key.trim().is_empty();
                                    let plat_col = stream_platform_color(target.platform);
                                    let plat = target.platform;
                                    egui::Frame::new()
                                        .fill(theme::ELEVATED)
                                        .stroke(Stroke::new(
                                            1.0,
                                            if target.enabled && has_key {
                                                plat_col
                                            } else {
                                                theme::LINE
                                            },
                                        ))
                                        .corner_radius(CornerRadius::same(7))
                                        .inner_margin(egui::Margin::same(8))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.add_enabled(
                                                    !is_live,
                                                    egui::Checkbox::without_text(
                                                        &mut target.enabled,
                                                    ),
                                                );
                                                icons::draw_stream_platform_logo(
                                                    ui,
                                                    target.platform,
                                                    18.0,
                                                );
                                                ui.label(
                                                    RichText::new(&target.name)
                                                        .strong()
                                                        .size(12.5)
                                                        .color(theme::INK),
                                                );
                                                ui.label(
                                                    RichText::new(target.canvas.short_label())
                                                        .monospace()
                                                        .size(10.0)
                                                        .color(if target.canvas
                                                            == CanvasTarget::Vertical
                                                        {
                                                            theme::TIKTOK
                                                        } else {
                                                            theme::TWITCH
                                                        }),
                                                );
                                                if has_key {
                                                    ui.label(
                                                        RichText::new("READY")
                                                            .monospace()
                                                            .strong()
                                                            .size(10.0)
                                                            .color(theme::OK),
                                                    );
                                                }
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        if let Some(url) =
                                                            connect::platform_stream_key_url(
                                                                target.platform,
                                                            )
                                                            && ui
                                                                .small_button("Get Key")
                                                                .on_hover_text(format!(
                                                                    "Open {} Stream Key dashboard directly",
                                                                    target.name
                                                                ))
                                                                .clicked()
                                                        {
                                                            match connect::open_url_in_browser(url)
                                                            {
                                                                Ok(()) => {
                                                                    toast_msg = Some(format!(
                                                                        "Opened {} stream settings — copy key & click Paste Key",
                                                                        target.name
                                                                    ));
                                                                }
                                                                Err(e) => toast_msg = Some(e),
                                                            }
                                                        }
                                                        if ui
                                                            .add_enabled(
                                                                !is_live,
                                                                egui::Button::new(
                                                                    RichText::new("Paste Key")
                                                                        .size(11.0)
                                                                        .color(theme::ACCENT),
                                                                )
                                                                .small(),
                                                            )
                                                            .on_hover_text(
                                                                "Paste stream key from clipboard, save, and auto-connect live chat",
                                                            )
                                                            .clicked()
                                                        {
                                                            if let Some(clip) =
                                                                connect::read_clipboard_text()
                                                            {
                                                                target.stream_key = clip;
                                                                target.enabled = true;
                                                                save_needed = true;
                                                                auto_chat_platforms.push(plat);
                                                                toast_msg = Some(format!(
                                                                    "Saved {} stream key & auto-connected chat!",
                                                                    target.name
                                                                ));
                                                            } else {
                                                                toast_msg = Some(
                                                                    "Clipboard empty — click Get Key and copy your stream key"
                                                                        .to_owned(),
                                                                );
                                                            }
                                                        }
                                                    },
                                                );
                                            });
                                            // Inline saved Chat Channel handle right under Stream Key so linking either
                                            // automatically saves & connects live chat without switching tabs!
                                            let chat_draft_opt = match plat {
                                                StreamPlatform::Twitch => Some((
                                                    &mut self.twitch_channel_draft,
                                                    "Twitch username (auto-connects & saves chat)",
                                                )),
                                                StreamPlatform::YouTube => Some((
                                                    &mut self.youtube_channel_draft,
                                                    "YouTube @handle or live URL (auto-connects chat)",
                                                )),
                                                StreamPlatform::Kick => Some((
                                                    &mut self.kick_channel_draft,
                                                    "Kick channel name (auto-connects chat)",
                                                )),
                                                _ => None,
                                            };
                                            if let Some((draft, hint_txt)) = chat_draft_opt {
                                                ui.add_space(4.0);
                                                ui.horizontal(|ui| {
                                                    ui.label(
                                                        RichText::new("Chat:")
                                                            .size(10.5)
                                                            .color(theme::MUTED),
                                                    );
                                                    let resp = ui.add_sized(
                                                        egui::vec2((inner_w - 110.0).max(140.0), 22.0),
                                                        egui::TextEdit::singleline(draft)
                                                            .hint_text(hint_txt),
                                                    );
                                                    let hit_enter = resp.lost_focus()
                                                        && ctx.input(|i| i.key_pressed(egui::Key::Enter));
                                                    if (ui.small_button("Link").clicked() || hit_enter)
                                                        && !draft.trim().is_empty()
                                                    {
                                                        save_needed = true;
                                                        auto_chat_platforms.push(plat);
                                                        toast_msg = Some(format!(
                                                            "Saved & auto-connected {} chat!",
                                                            target.name
                                                        ));
                                                    }
                                                });
                                            }
                                            if let Some(hint) =
                                                connect::platform_key_hint(target.platform)
                                            {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(hint)
                                                            .size(10.0)
                                                            .color(theme::MUTED),
                                                    )
                                                    .wrap(),
                                                );
                                            }
                                        });
                                    ui.add_space(5.0);
                                }
                                for plat in auto_chat_platforms {
                                    self.auto_connect_chat_for_platform(plat);
                                }
                            }
                        }
                    });
            });

        if save_needed {
            let _ = self.save_studio_config();
        }
        if let Some(msg) = toast_msg {
            self.toast(msg);
        }
        if let Some(tab) = jump_to_settings {
            self.close_fast_connect();
            self.settings_tab = tab;
            self.show_settings_modal = true;
        }
    }

    /// Pre-Flight Go-Live Broadcast Setup modal: lets the streamer verify/edit Stream Name,
    /// Game/Genre, Tags, Language, per-platform targets (Twitch / TikTok / YouTube / Kick),
    /// Canvas routing (16:9 / 9:16), and Mic status right before going live.
    fn draw_go_live_modal(&mut self, ctx: &egui::Context) {
        let anim_t = self.go_live_spring.value.clamp(0.0, 1.0);
        if !self.show_go_live_modal && anim_t <= 0.01 {
            return;
        }
        let interactive = self.show_go_live_modal;
        if interactive && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.close_go_live_modal();
            return;
        }

        let vp = ctx.content_rect();
        let can_dismiss_scrim = interactive && !self.go_live_just_opened;
        let mut dismiss = false;
        egui::Area::new(egui::Id::unique("go_live_backdrop_scrim"))
            .order(egui::Order::Middle)
            .fixed_pos(vp.min)
            .interactable(can_dismiss_scrim)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(vp.size(), egui::Sense::click());
                ui.painter().rect_filled(
                    rect,
                    0.0,
                    Color32::from_rgba_unmultiplied(0, 0, 0, (175.0 * anim_t) as u8),
                );
                if can_dismiss_scrim && resp.clicked() {
                    dismiss = true;
                }
            });

        if dismiss {
            self.close_go_live_modal();
            return;
        }

        let [modal_w, modal_h] = layout::compute_add_source_modal_size([vp.width(), vp.height()]);
        let slide_y = if self.reduced_motion {
            0.0
        } else {
            (1.0 - anim_t) * 16.0
        };
        let sheet_pos = Pos2::new(
            (vp.center().x - modal_w * 0.5).max(vp.left() + 12.0),
            (vp.center().y + slide_y - modal_h * 0.5).max(vp.top() + 12.0),
        );

        let mut toast_msg: Option<String> = None;
        let mut do_go_live = false;
        let mut do_test_stream = false;
        let mut do_save_close = false;
        let mut do_cancel = false;

        egui::Area::new(egui::Id::unique("go_live_preflight_sheet"))
            .order(egui::Order::Foreground)
            .fixed_pos(sheet_pos)
            .interactable(interactive)
            .show(ctx, |ui| {
                ui.multiply_opacity(anim_t);
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .stroke(Stroke::new(1.0, theme::ACCENT))
                    .corner_radius(CornerRadius::same(10))
                    .shadow(egui::Shadow {
                        offset: [0, 14],
                        blur: 32,
                        spread: 2,
                        color: Color32::from_rgba_unmultiplied(0, 0, 0, (160.0 * anim_t) as u8),
                    })
                    .inner_margin(egui::Margin::same(14))
                    .show(ui, |ui| {
                        let inner_w = (modal_w - 28.0).max(280.0);
                        let inner_h = (modal_h - 28.0).max(300.0);
                        ui.set_min_size(egui::vec2(inner_w, inner_h));
                        ui.set_max_size(egui::vec2(inner_w, inner_h));

                        // Header
                        ui.horizontal(|ui| {
                            icons::draw(ui, IconKind::Bolt, 16.0, theme::ACCENT);
                            ui.label(
                                RichText::new("Go Live — Broadcast Info & Check")
                                    .strong()
                                    .size(14.5)
                                    .color(theme::INK),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .add_sized(
                                            egui::vec2(64.0, 26.0),
                                            egui::Button::new("Cancel"),
                                        )
                                        .on_hover_text("Cancel (Esc)")
                                        .clicked()
                                    {
                                        do_cancel = true;
                                    }
                                },
                            );
                        });
                        ui.add_space(4.0);
                        ui.separator();
                        ui.add_space(6.0);

                        let footer_h = 42.0;
                        let scroll_h = (ui.available_height() - footer_h - 8.0).max(160.0);

                        egui::ScrollArea::vertical()
                            .id_salt("go_live_preflight_scroll")
                            .auto_shrink([false, false])
                            .max_height(scroll_h)
                            .show(ui, |ui| {
                                let content_w = (inner_w - 10.0).max(240.0);
                                ui.set_max_width(content_w);

                                // 0. Shared vs Separate Per-Platform Title & Genre Mode
                                if let Some(idx) = widgets::segmented_control(
                                    ui,
                                    "go_live_title_mode_seg",
                                    None,
                                    &["Same Title for All", "Separate per Platform (TW / YT / TT / KK)"],
                                    if self.broadcast_info.same_for_all { 0 } else { 1 },
                                    self.go_live_mode_spring.value,
                                    28.0,
                                    (content_w - 10.0) * 0.5,
                                ) {
                                    self.broadcast_info.same_for_all = idx == 0;
                                    self.go_live_mode_spring
                                        .set_target(idx as f32, self.reduced_motion);
                                }
                                ui.add_space(8.0);

                                if self.broadcast_info.same_for_all {
                                    // 1. Shared Stream Title (Name)
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new("STREAM NAME / TITLE (ALL PLATFORMS)")
                                                .strong()
                                                .size(10.5)
                                                .color(theme::MUTED),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if ui
                                                    .small_button("Copy Title")
                                                    .on_hover_text(
                                                        "Copy stream title to clipboard for Twitch/TikTok/YouTube/Kick",
                                                    )
                                                    .clicked()
                                                {
                                                    match connect::write_clipboard_text(
                                                        self.broadcast_info.title.trim(),
                                                    ) {
                                                        Ok(()) => {
                                                            toast_msg = Some(
                                                                "Copied stream title to clipboard"
                                                                    .to_owned(),
                                                            );
                                                        }
                                                        Err(e) => toast_msg = Some(e),
                                                    }
                                                }
                                                ui.label(
                                                    RichText::new(format!(
                                                        "{}/140",
                                                        self.broadcast_info.title.chars().count()
                                                    ))
                                                    .monospace()
                                                    .size(10.0)
                                                    .color(theme::MUTED),
                                                );
                                            },
                                        );
                                    });
                                    let title_edit = ui.add_sized(
                                        egui::vec2(content_w, 30.0),
                                        egui::TextEdit::singleline(&mut self.broadcast_info.title)
                                            .char_limit(140)
                                            .hint_text("e.g. Ranked Grind — Road to Immortal!"),
                                    );
                                    if self.go_live_just_opened {
                                        title_edit.request_focus();
                                        self.go_live_just_opened = false;
                                    }

                                    ui.add_space(8.0);

                                    // 2. Shared Game / Category / Genre
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new("GAME / GENRE / CATEGORY")
                                                .strong()
                                                .size(10.5)
                                                .color(theme::MUTED),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if ui.small_button("Copy Genre").clicked() {
                                                    match connect::write_clipboard_text(
                                                        self.broadcast_info.category.trim(),
                                                    ) {
                                                        Ok(()) => {
                                                            toast_msg = Some(
                                                                "Copied game/genre to clipboard"
                                                                    .to_owned(),
                                                            );
                                                        }
                                                        Err(e) => toast_msg = Some(e),
                                                    }
                                                }
                                            },
                                        );
                                    });
                                    ui.add_sized(
                                        egui::vec2(content_w, 28.0),
                                        egui::TextEdit::singleline(&mut self.broadcast_info.category)
                                            .hint_text("e.g. Valorant, Bloodborne, Just Chatting..."),
                                    );
                                    ui.add_space(4.0);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                                        for &genre in connect::QUICK_GENRES {
                                            let active = self
                                                .broadcast_info
                                                .category
                                                .eq_ignore_ascii_case(genre);
                                            if widgets::filter_pill(ui, genre, active, theme::ACCENT)
                                                .clicked()
                                            {
                                                self.broadcast_info.category = genre.to_owned();
                                            }
                                        }
                                    });
                                } else {
                                    self.go_live_just_opened = false;
                                    // Separate per-platform Title & Game/Genre cards for Twitch, YouTube, TikTok & Kick
                                    for (plat, label, col, title_slot, cat_slot) in [
                                        (
                                            ChatPlatform::Twitch,
                                            "Twitch",
                                            theme::TWITCH,
                                            &mut self.broadcast_info.twitch_title,
                                            &mut self.broadcast_info.twitch_category,
                                        ),
                                        (
                                            ChatPlatform::YouTube,
                                            "YouTube",
                                            theme::YOUTUBE,
                                            &mut self.broadcast_info.youtube_title,
                                            &mut self.broadcast_info.youtube_category,
                                        ),
                                        (
                                            ChatPlatform::TikTok,
                                            "TikTok",
                                            theme::TIKTOK,
                                            &mut self.broadcast_info.tiktok_title,
                                            &mut self.broadcast_info.tiktok_category,
                                        ),
                                        (
                                            ChatPlatform::Kick,
                                            "Kick",
                                            theme::KICK,
                                            &mut self.broadcast_info.kick_title,
                                            &mut self.broadcast_info.kick_category,
                                        ),
                                    ] {
                                        egui::Frame::new()
                                            .fill(theme::ELEVATED)
                                            .stroke(Stroke::new(1.0, col))
                                            .corner_radius(CornerRadius::same(6))
                                            .inner_margin(egui::Margin::symmetric(8, 6))
                                            .show(ui, |ui| {
                                                ui.horizontal(|ui| {
                                                    icons::draw_chat_platform_logo(ui, plat, 15.0);
                                                    ui.label(
                                                        RichText::new(label)
                                                            .strong()
                                                            .size(11.5)
                                                            .color(theme::INK),
                                                    );
                                                    ui.add_sized(
                                                        egui::vec2(
                                                            (content_w - 235.0).max(140.0),
                                                            24.0,
                                                        ),
                                                        egui::TextEdit::singleline(title_slot)
                                                            .char_limit(140)
                                                            .hint_text(format!(
                                                                "{label} title (blank = default)"
                                                            )),
                                                    );
                                                    ui.add_sized(
                                                        egui::vec2(120.0, 24.0),
                                                        egui::TextEdit::singleline(cat_slot)
                                                            .hint_text("Game / Genre"),
                                                    );
                                                });
                                            });
                                        ui.add_space(4.0);
                                    }
                                }

                                // Twitch Auto-Sync Bar (uses Twitch Helix PATCH /helix/channels!)
                                ui.add_space(6.0);
                                let has_tw_auth = !self.twitch_oauth_draft.trim().is_empty();
                                egui::Frame::new()
                                    .fill(Color32::from_rgba_unmultiplied(145, 70, 255, 22))
                                    .stroke(Stroke::new(1.0, theme::TWITCH))
                                    .corner_radius(CornerRadius::same(6))
                                    .inner_margin(egui::Margin::symmetric(8, 6))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            icons::draw_chat_platform_logo(
                                                ui,
                                                ChatPlatform::Twitch,
                                                16.0,
                                            );
                                            ui.label(
                                                RichText::new("Twitch Title & Game Auto-Update:")
                                                    .strong()
                                                    .size(11.5)
                                                    .color(theme::INK),
                                            );
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if has_tw_auth
                                                        && ui
                                                            .add(
                                                                egui::Button::new(
                                                                    RichText::new("Push to Twitch")
                                                                        .strong()
                                                                        .size(11.0)
                                                                        .color(Color32::WHITE),
                                                                )
                                                                .fill(theme::TWITCH),
                                                            )
                                                            .clicked()
                                                    {
                                                        self.trigger_twitch_broadcast_sync();
                                                    }
                                                    if ui
                                                        .small_button("Paste Token")
                                                        .on_hover_text(
                                                            "Paste Twitch token from clipboard & push title/game to Twitch",
                                                        )
                                                        .clicked()
                                                    {
                                                        if let Some(tok) =
                                                            connect::read_clipboard_text()
                                                                .and_then(|s| {
                                                                    connect::normalize_twitch_oauth_token(
                                                                        &s,
                                                                    )
                                                                })
                                                        {
                                                            self.twitch_oauth_draft = tok;
                                                            self.auto_connect_chat = true;
                                                            let _ = self.save_studio_config();
                                                            self.trigger_twitch_broadcast_sync();
                                                            self.auto_connect_chat_for_platform(
                                                                StreamPlatform::Twitch,
                                                            );
                                                        } else {
                                                            toast_msg = Some(
                                                                "Clipboard empty — click Get Twitch Auth first"
                                                                    .to_owned(),
                                                            );
                                                        }
                                                    }
                                                    if ui
                                                        .small_button("Get Twitch Auth")
                                                        .on_hover_text(
                                                            "On twitchtokengenerator.com, choose Custom Scope Token, check 'channel:manage:broadcast' (+ chat:read/edit), copy Access Token, then click Paste Token",
                                                        )
                                                        .clicked()
                                                    {
                                                        let _ = connect::open_url_in_browser(
                                                            connect::TWITCH_CHAT_OAUTH_URL,
                                                        );
                                                        toast_msg = Some(
                                                            "Enable 'channel:manage:broadcast' on twitchtokengenerator.com, copy Access Token & click Paste Token"
                                                                .to_owned(),
                                                        );
                                                    }
                                                },
                                            );
                                        });
                                        if let Some(st) = &self.twitch_sync_status {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(st)
                                                        .size(10.5)
                                                        .color(theme::MUTED),
                                                )
                                                .wrap(),
                                            );
                                        }
                                    });

                                ui.add_space(8.0);

                                // 3. Tags, Language & Mature flag
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Tags").size(11.5).color(theme::MUTED),
                                    );
                                    ui.add_sized(
                                        egui::vec2((content_w - 235.0).max(120.0), 26.0),
                                        egui::TextEdit::singleline(&mut self.broadcast_info.tags)
                                            .hint_text("English, Competitive, Ranked"),
                                    );
                                    egui::ComboBox::from_id_salt("go_live_lang_combo")
                                        .width(90.0)
                                        .selected_text(&self.broadcast_info.language)
                                        .show_ui(ui, |ui| {
                                            for lang in [
                                                "English",
                                                "Spanish",
                                                "French",
                                                "German",
                                                "Portuguese",
                                                "Arabic",
                                                "Japanese",
                                                "Other",
                                            ] {
                                                ui.selectable_value(
                                                    &mut self.broadcast_info.language,
                                                    lang.to_owned(),
                                                    lang,
                                                );
                                            }
                                        });
                                    ui.checkbox(&mut self.broadcast_info.mature_content, "18+");
                                });

                                ui.add_space(10.0);
                                ui.separator();
                                ui.add_space(6.0);

                                // 4. Per-Platform Destinations (Twitch / TikTok / YouTube / Kick)
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("PLATFORMS & SYNC DASHBOARDS")
                                            .strong()
                                            .size(10.5)
                                            .color(theme::MUTED),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                RichText::new(
                                                    "Edit Info copies your title & opens that platform's live dashboard",
                                                )
                                                .size(10.0)
                                                .color(theme::MUTED),
                                            );
                                        },
                                    );
                                });
                                ui.add_space(4.0);

                                for target in &mut self.stream_targets {
                                    let has_key = !target.stream_key.trim().is_empty();
                                    let plat_col = stream_platform_color(target.platform);
                                    egui::Frame::new()
                                        .fill(theme::ELEVATED)
                                        .stroke(Stroke::new(
                                            1.0,
                                            if target.enabled && has_key {
                                                plat_col
                                            } else if target.enabled {
                                                theme::WARN
                                            } else {
                                                theme::LINE
                                            },
                                        ))
                                        .corner_radius(CornerRadius::same(6))
                                        .inner_margin(egui::Margin::symmetric(8, 6))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.add(egui::Checkbox::without_text(
                                                    &mut target.enabled,
                                                ));
                                                icons::draw_stream_platform_logo(
                                                    ui,
                                                    target.platform,
                                                    17.0,
                                                );
                                                ui.label(
                                                    RichText::new(&target.name)
                                                        .strong()
                                                        .size(12.0)
                                                        .color(theme::INK),
                                                );

                                                // Quick 16:9 / 9:16 screen selector right in Go Live
                                                let canvas_lbl = target.canvas.short_label();
                                                let canvas_col =
                                                    if target.canvas == CanvasTarget::Vertical {
                                                        theme::TIKTOK
                                                    } else {
                                                        theme::TWITCH
                                                    };
                                                if widgets::filter_pill(
                                                    ui,
                                                    canvas_lbl,
                                                    true,
                                                    canvas_col,
                                                )
                                                .on_hover_text(
                                                    "Click to toggle between 16:9 Landscape and 9:16 Vertical screen",
                                                )
                                                .clicked()
                                                {
                                                    target.canvas =
                                                        if target.canvas == CanvasTarget::Landscape
                                                        {
                                                            CanvasTarget::Vertical
                                                        } else {
                                                            CanvasTarget::Landscape
                                                        };
                                                }

                                                if has_key {
                                                    ui.label(
                                                        RichText::new("KEY READY")
                                                            .monospace()
                                                            .strong()
                                                            .size(9.5)
                                                            .color(theme::OK),
                                                    );
                                                } else if target.enabled {
                                                    ui.label(
                                                        RichText::new("NEEDS KEY")
                                                            .monospace()
                                                            .strong()
                                                            .size(9.5)
                                                            .color(theme::WARN),
                                                    );
                                                }

                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        if let Some(mgr_url) =
                                                            connect::platform_stream_manager_url(
                                                                target.platform,
                                                            )
                                                            && ui
                                                                .small_button("Edit Info")
                                                                .on_hover_text(format!(
                                                                    "Copy your Title & open {} dashboard to verify title/genre",
                                                                    target.name
                                                                ))
                                                                .clicked()
                                                        {
                                                            let _ = connect::write_clipboard_text(
                                                                self.broadcast_info
                                                                    .title_for(target.platform),
                                                            );
                                                            match connect::open_url_in_browser(
                                                                mgr_url,
                                                            ) {
                                                                Ok(()) => {
                                                                    toast_msg = Some(format!(
                                                                        "Copied title & opened {} dashboard",
                                                                        target.name
                                                                    ));
                                                                }
                                                                Err(e) => toast_msg = Some(e),
                                                            }
                                                        }
                                                        if !has_key {
                                                            if ui
                                                                .small_button("Paste Key")
                                                                .clicked()
                                                            {
                                                                if let Some(k) =
                                                                    connect::read_clipboard_text()
                                                                {
                                                                    target.stream_key = k;
                                                                    target.enabled = true;
                                                                    toast_msg = Some(format!(
                                                                        "Pasted {} stream key",
                                                                        target.name
                                                                    ));
                                                                } else {
                                                                    toast_msg = Some(
                                                                        "Clipboard is empty"
                                                                            .to_owned(),
                                                                    );
                                                                }
                                                            }
                                                            if let Some(key_url) =
                                                                connect::platform_stream_key_url(
                                                                    target.platform,
                                                                )
                                                                && ui
                                                                    .small_button("Get Key")
                                                                    .clicked()
                                                            {
                                                                let _ = connect::open_url_in_browser(
                                                                    key_url,
                                                                );
                                                            }
                                                        }
                                                    },
                                                );
                                            });
                                        });
                                    ui.add_space(4.0);
                                }

                                ui.add_space(6.0);

                                // 5. Pre-Flight Technical & Mic Check Strip
                                let mut any_mic_muted = false;
                                for t in &self.audio_tracks {
                                    if t.kind == AudioDeviceKind::InputMic && t.muted {
                                        any_mic_muted = true;
                                    }
                                }
                                let enabled_land = self
                                    .stream_targets
                                    .iter()
                                    .any(|t| t.enabled && t.canvas == CanvasTarget::Landscape);
                                let enabled_vert = self
                                    .stream_targets
                                    .iter()
                                    .any(|t| t.enabled && t.canvas == CanvasTarget::Vertical);
                                let ldim = self.landscape_res.dimensions();
                                let vdim = self.vertical_res.dimensions();
                                let delay_str = if self.stream_delay_secs == 0 {
                                    "Delay: Off".to_owned()
                                } else {
                                    let mb = (self.stream_delay_secs as f32
                                        * (self.stream_bitrate_kbps as f32 / 8.0))
                                        / 1024.0;
                                    format!("Delay: {}s (~{:.0} MB RAM)", self.stream_delay_secs, mb.max(1.0))
                                };
                                let out_summary = match (enabled_land, enabled_vert) {
                                    (true, true) => format!(
                                        "Dual Output: 16:9 {}x{} + 9:16 {}x{} @ {}fps · {} kbps · {}",
                                        ldim[0],
                                        ldim[1],
                                        vdim[0],
                                        vdim[1],
                                        self.output_fps,
                                        self.stream_bitrate_kbps,
                                        delay_str
                                    ),
                                    (false, true) => format!(
                                        "Vertical Output: 9:16 {}x{} @ {}fps · {} kbps · {}",
                                        vdim[0], vdim[1], self.output_fps, self.stream_bitrate_kbps, delay_str
                                    ),
                                    _ => format!(
                                        "Landscape Output: 16:9 {}x{} @ {}fps · {} kbps · {}",
                                        ldim[0], ldim[1], self.output_fps, self.stream_bitrate_kbps, delay_str
                                    ),
                                };
                                egui::Frame::new()
                                    .fill(theme::BG_DEEP)
                                    .stroke(Stroke::new(
                                        1.0,
                                        if any_mic_muted {
                                            theme::WARN
                                        } else {
                                            theme::LINE
                                        },
                                    ))
                                    .corner_radius(CornerRadius::same(6))
                                    .inner_margin(egui::Margin::symmetric(10, 7))
                                    .show(ui, |ui| {
                                        ui.label(
                                            RichText::new(out_summary)
                                                .monospace()
                                                .size(10.5)
                                                .color(theme::MUTED),
                                        );
                                        ui.add_space(4.0);
                                        ui.horizontal_wrapped(|ui| {
                                            ui.label(
                                                RichText::new("Stream Res:")
                                                    .size(11.0)
                                                    .color(theme::MUTED),
                                            );
                                            for &(lbl, preset) in &[
                                                ("1920x1080", LandscapeResolution::P1080),
                                                ("1664x936", LandscapeResolution::P936),
                                                ("1600x900", LandscapeResolution::P900),
                                                ("1280x720", LandscapeResolution::P720),
                                                ("2560x1440", LandscapeResolution::P1440),
                                                ("1440x1080", LandscapeResolution::P1440x1080),
                                            ] {
                                                let sel = self.landscape_res == preset;
                                                if ui.selectable_label(sel, lbl).clicked() {
                                                    self.set_landscape_resolution(preset);
                                                }
                                            }
                                            let is_stretched =
                                                self.active_scene_capture_is_stretched();
                                            if ui
                                                .selectable_label(
                                                    is_stretched,
                                                    "Stretch 4:3 to 16:9",
                                                )
                                                .on_hover_text(
                                                    "Stretch 1440x1080 game cleanly across 1920x1080 with no crop or black bars",
                                                )
                                                .clicked()
                                            {
                                                self.set_active_scene_capture_fit(
                                                    if is_stretched {
                                                        LayerFitMode::Cover
                                                    } else {
                                                        LayerFitMode::Stretch
                                                    },
                                                );
                                            }
                                        });
                                        ui.add_space(4.0);
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new("Anti-Snipe Delay:")
                                                    .size(11.0)
                                                    .color(theme::MUTED),
                                            );
                                            for &(lbl, secs) in &[
                                                ("Off", 0u32),
                                                ("15s", 15),
                                                ("30s", 30),
                                                ("60s", 60),
                                                ("120s", 120),
                                            ] {
                                                let sel = self.stream_delay_secs == secs;
                                                if ui.selectable_label(sel, lbl).clicked() {
                                                    self.stream_delay_secs = secs;
                                                    let _ = self.save_studio_config();
                                                }
                                            }
                                        });
                                        if any_mic_muted {
                                            ui.add_space(4.0);
                                            ui.horizontal(|ui| {
                                                ui.label(
                                                    RichText::new(
                                                        "Warning: Your Microphone is currently MUTED.",
                                                    )
                                                    .strong()
                                                    .size(11.5)
                                                    .color(theme::WARN),
                                                );
                                                if ui.small_button("Unmute Mic").clicked() {
                                                    for tr in &mut self.audio_tracks {
                                                        if tr.kind == AudioDeviceKind::InputMic {
                                                            tr.muted = false;
                                                            if let Some(m) = &self.audio_mixer {
                                                                m.set_track_muted(tr.id, false);
                                                            }
                                                        }
                                                    }
                                                    toast_msg =
                                                        Some("Microphone unmuted!".to_owned());
                                                }
                                            });
                                        }
                                    });
                            });

                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(6.0);

                        // Footer action bar
                        let ready_count = self
                            .stream_targets
                            .iter()
                            .filter(|t| t.enabled && !t.stream_key.trim().is_empty())
                            .count();
                        ui.horizontal(|ui| {
                            if ui
                                .add_sized(
                                    egui::vec2(110.0, 30.0),
                                    egui::Button::new("Save Info Only"),
                                )
                                .clicked()
                            {
                                do_save_close = true;
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let go_label = if ready_count > 0 {
                                        format!(
                                            "Confirm & Go Live ({} {})",
                                            ready_count,
                                            if ready_count == 1 {
                                                "Platform"
                                            } else {
                                                "Platforms"
                                            }
                                        )
                                    } else {
                                        "Add Stream Key to Go Live".to_owned()
                                    };
                                    let btn = ui.add_sized(
                                        egui::vec2(196.0, 30.0),
                                        egui::Button::new(
                                            RichText::new(go_label)
                                                .strong()
                                                .color(theme::INK_ON_WHITE),
                                        )
                                        .fill(if ready_count > 0 {
                                            theme::ACCENT
                                        } else {
                                            theme::WARN
                                        }),
                                    );
                                    if btn.clicked() {
                                        do_go_live = true;
                                    }
                                    let test_btn = ui
                                        .add_sized(
                                            egui::vec2(154.0, 30.0),
                                            egui::Button::new(
                                                RichText::new("Test Stream (No VOD)")
                                                    .strong()
                                                    .size(11.5)
                                                    .color(theme::INK),
                                            )
                                            .fill(theme::ELEVATED)
                                            .stroke(Stroke::new(1.0, theme::LINE_STRONG)),
                                        )
                                        .on_hover_text(
                                            "Private benchmark: encodes full stream locally on GPU-Direct NVENC to test FPS & input lag without going public or saving a VOD",
                                        );
                                    if test_btn.clicked() {
                                        do_test_stream = true;
                                    }
                                },
                            );
                        });
                    });
            });

        if let Some(msg) = toast_msg {
            self.toast(msg);
        }
        if do_cancel {
            self.close_go_live_modal();
        } else if do_save_close {
            let _ = self.save_studio_config();
            self.toast("Saved broadcast title, genre & tags");
            self.close_go_live_modal();
        } else if do_test_stream {
            let _ = self.save_studio_config();
            self.close_go_live_modal();
            self.start_test_stream();
        } else if do_go_live {
            let _ = self.save_studio_config();
            let twitch_enabled = self
                .stream_targets
                .iter()
                .any(|t| t.enabled && t.platform == StreamPlatform::Twitch);
            if twitch_enabled && !self.twitch_oauth_draft.trim().is_empty() {
                self.trigger_twitch_broadcast_sync();
            }
            self.close_go_live_modal();
            self.start_stream();
        }
    }

    /// Anchored popover for Privacy Shield (Game-Only) when using Primary Display capture.
    fn draw_privacy_popover(&mut self, ctx: &egui::Context) {
        if !self.show_privacy_popover {
            return;
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.show_privacy_popover = false;
            return;
        }
        let vp = ctx.content_rect();
        let mut dismiss = false;
        egui::Area::new(egui::Id::unique("privacy_popover_scrim"))
            .order(egui::Order::Middle)
            .fixed_pos(vp.min)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(vp.size(), egui::Sense::click());
                ui.painter().rect_filled(
                    rect,
                    0.0,
                    Color32::from_rgba_unmultiplied(0, 0, 0, 110),
                );
                if resp.clicked() {
                    dismiss = true;
                }
            });
        if dismiss {
            self.show_privacy_popover = false;
            return;
        }

        let pop_w = 340.0f32.min(vp.width() - 24.0);
        let pop_x = self
            .privacy_popover_anchor
            .x
            .clamp(vp.left() + 12.0, (vp.right() - pop_w - 12.0).max(vp.left() + 12.0));
        let pop_y = (self.privacy_popover_anchor.y).clamp(vp.top() + 36.0, vp.bottom() - 220.0);

        let mut changed = false;
        egui::Area::new(egui::Id::unique("privacy_popover_card"))
            .order(egui::Order::Foreground)
            .fixed_pos(Pos2::new(pop_x, pop_y))
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .stroke(Stroke::new(1.0, theme::LINE_STRONG))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(egui::Margin::same(14))
                    .show(ui, |ui| {
                        ui.set_width(pop_w - 28.0);
                        ui.horizontal(|ui| {
                            icons::draw(ui, IconKind::Lock, 15.0, theme::INK);
                            ui.label(
                                RichText::new("Privacy Shield (Game-Only)")
                                    .strong()
                                    .size(13.5)
                                    .color(theme::INK),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button("Close").clicked() {
                                        self.show_privacy_popover = false;
                                    }
                                },
                            );
                        });
                        ui.add_space(4.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "Use Primary Display for maximum FPS (single-device DXGI capture) while automatically hiding Discord, browser tabs, and desktop whenever you Alt-Tab out of your game.",
                                )
                                .size(11.0)
                                .color(theme::MUTED),
                            )
                            .wrap(),
                        );
                        ui.add_space(8.0);

                        if widgets::studio_button(
                            ui,
                            if self.privacy_shield_enabled {
                                "Privacy Shield: Enabled (Click to Turn Off)"
                            } else {
                                "Enable Privacy Shield (Game-Only)"
                            },
                            Some(IconKind::Lock),
                            if self.privacy_shield_enabled {
                                StudioButtonStyle::Primary
                            } else {
                                StudioButtonStyle::Subtle
                            },
                            30.0,
                        )
                        .clicked()
                        {
                            self.privacy_shield_enabled = !self.privacy_shield_enabled;
                            changed = true;
                        }

                        ui.add_space(8.0);
                        ui.label(
                            RichText::new("ALLOWED GAME WINDOW TITLE")
                                .strong()
                                .size(10.5)
                                .color(theme::MUTED),
                        );
                        ui.add_space(4.0);
                        let resp = ui.add_sized(
                            egui::vec2(pop_w - 32.0, 28.0),
                            egui::TextEdit::singleline(&mut self.privacy_shield_game)
                                .hint_text("e.g. VALORANT"),
                        );
                        if resp.changed() {
                            changed = true;
                        }
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                            for &preset in &["VALORANT", "Counter-Strike 2", "Overwatch", "Apex Legends"] {
                                let sel = self.privacy_shield_game.eq_ignore_ascii_case(preset);
                                if widgets::filter_pill(ui, preset, sel, theme::ACCENT).clicked() {
                                    self.privacy_shield_game = preset.to_owned();
                                    self.privacy_shield_enabled = true;
                                    changed = true;
                                }
                            }
                        });
                        if !self.windows.is_empty() {
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new("OPEN WINDOWS")
                                    .strong()
                                    .size(10.0)
                                    .color(theme::MUTED),
                            );
                            ui.add_space(3.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                                for win in self.windows.iter().take(6) {
                                    let t = win.title.trim();
                                    if t.is_empty() {
                                        continue;
                                    }
                                    let short: String = if t.chars().count() > 20 {
                                        let mut s: String = t.chars().take(18).collect();
                                        s.push_str("..");
                                        s
                                    } else {
                                        t.to_owned()
                                    };
                                    let sel = self.privacy_shield_game.eq_ignore_ascii_case(t);
                                    if widgets::filter_pill(ui, &short, sel, theme::OK).clicked() {
                                        self.privacy_shield_game = t.to_owned();
                                        self.privacy_shield_enabled = true;
                                        changed = true;
                                    }
                                }
                            });
                        }
                    });
            });

        if changed {
            self.sync_gpu_direct_streams();
            let _ = self.save_studio_config();
        }
    }

    /// Compact anchored popover for configuring the 1-monitor transparent click-through In-Game Chat HUD.
    fn draw_hud_popover(&mut self, ctx: &egui::Context) {
        let anim_t = self.hud_popover_spring.value.clamp(0.0, 1.0);
        if !self.show_hud_popover && anim_t <= 0.01 {
            return;
        }
        let interactive = self.show_hud_popover;
        if interactive && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.show_hud_popover = false;
            self.hud_popover_spring.set_target(0.0, self.reduced_motion);
            return;
        }

        let vp = ctx.content_rect();
        let mut dismiss = false;
        egui::Area::new(egui::Id::unique("chat_hud_popover_scrim"))
            .order(egui::Order::Middle)
            .fixed_pos(vp.min)
            .interactable(interactive)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(vp.size(), egui::Sense::click());
                ui.painter().rect_filled(
                    rect,
                    0.0,
                    Color32::from_rgba_unmultiplied(0, 0, 0, (110.0 * anim_t) as u8),
                );
                if interactive && resp.clicked() {
                    dismiss = true;
                }
            });
        if dismiss {
            self.show_hud_popover = false;
            self.hud_popover_spring.set_target(0.0, self.reduced_motion);
            return;
        }

        let pop_w = 340.0f32.min(vp.width() - 24.0);
        let slide_y = if self.reduced_motion {
            0.0
        } else {
            (1.0 - anim_t) * -10.0
        };
        let pos_x = self
            .hud_popover_anchor
            .x
            .clamp(vp.left() + 12.0, (vp.right() - pop_w - 12.0).max(vp.left() + 12.0));
        let pos_y = (self.hud_popover_anchor.y + slide_y).max(vp.top() + 8.0);

        let mut push_test_msg = false;
        egui::Area::new(egui::Id::unique("chat_hud_popover"))
            .order(egui::Order::Foreground)
            .fixed_pos(Pos2::new(pos_x, pos_y))
            .interactable(interactive)
            .show(ctx, |ui| {
                ui.multiply_opacity(anim_t);
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .stroke(Stroke::new(
                        1.0,
                        if self.chat_hud_cfg.enabled {
                            theme::OK
                        } else {
                            theme::ACCENT
                        },
                    ))
                    .corner_radius(CornerRadius::same(10))
                    .shadow(egui::Shadow {
                        offset: [0, 12],
                        blur: 28,
                        spread: 2,
                        color: Color32::from_rgba_unmultiplied(0, 0, 0, (150.0 * anim_t) as u8),
                    })
                    .inner_margin(egui::Margin::same(14))
                    .show(ui, |ui| {
                        let inner_w = pop_w - 28.0;
                        ui.set_width(inner_w);

                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("1-Monitor Transparent Chat HUD")
                                    .strong()
                                    .size(13.5)
                                    .color(theme::INK),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button("Done").clicked() {
                                        self.show_hud_popover = false;
                                        self.hud_popover_spring
                                            .set_target(0.0, self.reduced_motion);
                                    }
                                },
                            );
                        });
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "Pure floating chat with platform icons and zero background box. Unlock to drag anywhere on screen and drag any corner or edge to resize.",
                                )
                                .size(11.0)
                                .color(theme::MUTED),
                            )
                            .wrap(),
                        );
                        ui.add_space(4.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "Latency note: On 1 monitor, topmost floating overlays can force DWM composition and add input delay in competitive FPS games (especially if Windows MPO is disabled). Turn Chat HUD off for zero-delay matches.",
                                )
                                .size(10.5)
                                .color(theme::WARN),
                            )
                            .wrap(),
                        );
                        ui.add_space(8.0);

                        let mut cfg_dirty = false;
                        if widgets::studio_button(
                            ui,
                            if self.chat_hud_cfg.enabled {
                                "Turn Off Chat HUD"
                            } else {
                                "Enable Floating Chat HUD"
                            },
                            Some(IconKind::Eye),
                            if self.chat_hud_cfg.enabled {
                                StudioButtonStyle::Danger
                            } else {
                                StudioButtonStyle::Primary
                            },
                            30.0,
                        )
                        .clicked()
                        {
                            self.chat_hud_cfg.enabled = !self.chat_hud_cfg.enabled;
                            cfg_dirty = true;
                        }

                        ui.add_space(6.0);
                        if widgets::studio_button(
                            ui,
                            if self.chat_hud_cfg.click_through {
                                "Unlock: Free-Roam Move & Resize"
                            } else {
                                "Lock HUD (Click-Through, No Background)"
                            },
                            Some(if self.chat_hud_cfg.click_through {
                                IconKind::Unlock
                            } else {
                                IconKind::Lock
                            }),
                            if self.chat_hud_cfg.click_through {
                                StudioButtonStyle::Subtle
                            } else {
                                StudioButtonStyle::ActiveWarn
                            },
                            30.0,
                        )
                        .clicked()
                        {
                            self.chat_hud_cfg.enabled = true;
                            self.chat_hud_cfg.click_through = !self.chat_hud_cfg.click_through;
                            cfg_dirty = true;
                        }

                        if !self.chat_hud_cfg.click_through {
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(
                                    "Placement active: drag the cyan frame anywhere on your screen or pull any corner/edge to resize.",
                                )
                                .size(10.5)
                                .color(theme::ACCENT),
                            );
                        }

                        ui.add_space(8.0);
                        let op_txt = format!("{:.0}%", self.chat_hud_cfg.opacity * 100.0);
                        if widgets::ruler_slider(
                            ui,
                            "Text Opacity",
                            &mut self.chat_hud_cfg.opacity,
                            0.20..=1.0,
                            0.92,
                            &op_txt,
                            theme::ACCENT,
                        ) {
                            cfg_dirty = true;
                        }
                        ui.add_space(4.0);

                        let mut w_f = self.chat_hud_cfg.width as f32;
                        let w_txt = format!("{} px", self.chat_hud_cfg.width);
                        if widgets::ruler_slider(
                            ui,
                            "Chat Width",
                            &mut w_f,
                            180.0..=900.0,
                            380.0,
                            &w_txt,
                            theme::ACCENT,
                        ) {
                            self.chat_hud_cfg.width = w_f.round() as i32;
                            cfg_dirty = true;
                        }
                        ui.add_space(4.0);

                        let mut h_f = self.chat_hud_cfg.height as f32;
                        let h_txt = format!("{} px", self.chat_hud_cfg.height);
                        if widgets::ruler_slider(
                            ui,
                            "Chat Height",
                            &mut h_f,
                            100.0..=800.0,
                            300.0,
                            &h_txt,
                            theme::ACCENT,
                        ) {
                            self.chat_hud_cfg.height = h_f.round() as i32;
                            cfg_dirty = true;
                        }
                        ui.add_space(4.0);

                        let mut f_f = self.chat_hud_cfg.font_size as f32;
                        let f_txt = format!("{} px", self.chat_hud_cfg.font_size);
                        if widgets::ruler_slider(
                            ui,
                            "Text & Icon Size",
                            &mut f_f,
                            11.0..=30.0,
                            16.0,
                            &f_txt,
                            theme::ACCENT,
                        ) {
                            self.chat_hud_cfg.font_size = f_f.round() as i32;
                            cfg_dirty = true;
                        }

                        ui.add_space(8.0);
                        if ui
                            .checkbox(
                                &mut self.chat_hud_cfg.hide_from_capture,
                                "Hide HUD from Stream Capture (only visible to you)",
                            )
                            .changed()
                        {
                            cfg_dirty = true;
                        }
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui.button("Preview Platform Icons").clicked() {
                                push_test_msg = true;
                            }
                            if ui.button("Reset Position").clicked() {
                                self.chat_hud_cfg.pos_x = None;
                                self.chat_hud_cfg.pos_y = None;
                                self.chat_hud_cfg.width = 380;
                                self.chat_hud_cfg.height = 300;
                                cfg_dirty = true;
                            }
                        });
                        if cfg_dirty {
                            let _ = self.save_studio_config();
                        }
                    });
            });

        if push_test_msg {
            self.chat_hud_cfg.enabled = true;
            for (platform, author, rgb_col, body) in [
                (
                    ChatPlatform::Twitch,
                    "ViewerGG",
                    [169, 112, 255],
                    "Twitch icon looking super crisp with zero box!",
                ),
                (
                    ChatPlatform::TikTok,
                    "tok_live",
                    [37, 244, 238],
                    "TikTok chat floating right over gameplay!",
                ),
                (
                    ChatPlatform::YouTube,
                    "YT_Fan",
                    [255, 110, 110],
                    "YouTube live message coming through clean.",
                ),
                (
                    ChatPlatform::Kick,
                    "KickClutch",
                    [83, 252, 24],
                    "Kick chat unified right alongside everyone else!",
                ),
            ] {
                self.push_chat_message(UnifiedChatMessage {
                    platform,
                    author: author.to_owned(),
                    author_rgb: rgb_col,
                    badges: vec![ChatBadge::Subscriber],
                    body: body.to_owned(),
                });
            }
        }
    }

    fn draw_viewport(&mut self, ui: &mut egui::Ui) {
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::VIEWPORT_BG)
                    .inner_margin(egui::Margin::same(12)),
            )
            .show(ui, |ui| {
                if let Some(err) = &self.capture_error {
                    egui::Frame::new()
                        .fill(Color32::from_rgb(45, 16, 20))
                        .stroke(Stroke::new(1.0, theme::LIVE))
                        .corner_radius(CornerRadius::same(5))
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.label(RichText::new(err).color(Color32::from_rgb(252, 165, 165)));
                        });
                    ui.add_space(6.0);
                }

                // Clean, non-overlapping transform inspector bar pinned cleanly ABOVE the canvas(es)
                let mut z_action: Option<(usize, bool)> = None;
                let mut history_action: Option<bool> = None;
                let mut refresh_web_id: Option<u64> = None;
                let mut open_web_window: Option<(String, u32, u32)> = None;
                let active_target = self.active_canvas;
                if let Some(sel_id) = self.selected_layer_id
                    && let Some(scene) = self.scenes.get_mut(self.active_scene)
                    && let Some((idx, layer)) =
                        scene.layers.iter_mut().enumerate().find(|(_, l)| l.id == sel_id)
                {
                    egui::Frame::new()
                        .fill(theme::SURFACE)
                        .stroke(Stroke::new(1.0, theme::LINE))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "[{}] {}",
                                        active_target.short_label(),
                                        layer.name
                                    ))
                                    .monospace()
                                    .size(11.5)
                                    .color(if layer.locked { theme::WARN } else { theme::INK }),
                                );

                                // Quick Lock / Unlock button right in the inspector
                                let lock_lbl = if layer.locked { "Locked" } else { "Unlocked" };
                                if widgets::top_pill_button(
                                    ui,
                                    if layer.locked {
                                        IconKind::Lock
                                    } else {
                                        IconKind::Unlock
                                    },
                                    lock_lbl,
                                    layer.locked.then_some(theme::WARN),
                                )
                                .clicked()
                                {
                                    layer.locked = !layer.locked;
                                }

                                // Frame & Crop customization sheet trigger (Edits 1902100962)
                                let cur_fit = layer.transform_for(active_target).fit_mode;
                                let frame_btn = widgets::top_pill_button(
                                    ui,
                                    IconKind::Monitor,
                                    &format!("Frame: {}", cur_fit.label()),
                                    self.show_framing_popover.then_some(theme::ACCENT),
                                )
                                .on_hover_text(
                                    "Customize Fill/Fit mode, Zoom, Pan, and Crop independently for Twitch 16:9 and TikTok 9:16",
                                );
                                if frame_btn.clicked() {
                                    self.framing_popover_anchor = Pos2::new(
                                        frame_btn.rect.left(),
                                        frame_btn.rect.bottom() + 6.0,
                                    );
                                    self.show_framing_popover = !self.show_framing_popover;
                                    self.framing_popover_spring.set_target(
                                        if self.show_framing_popover { 1.0 } else { 0.0 },
                                        self.reduced_motion,
                                    );
                                    self.framing_fit_spring.set_target(
                                        cur_fit.index() as f32,
                                        self.reduced_motion,
                                    );
                                }

                                ui.add_enabled_ui(!layer.locked, |ui| {
                                    ui.label(RichText::new("Scale").size(11.5).color(theme::MUTED));
                                    let t_cur = layer.transform_for(active_target);
                                    let mut scale = t_cur.width;
                                    if ui
                                        .add(
                                            egui::DragValue::new(&mut scale)
                                                .speed(0.01)
                                                .range(0.08..=1.5)
                                                .fixed_decimals(2),
                                        )
                                        .changed()
                                    {
                                        let ratio =
                                            (t_cur.height / t_cur.width.max(0.01)).clamp(0.2, 5.0);
                                        let tm = layer.transform_mut_for(active_target);
                                        tm.width = scale;
                                        tm.height = (scale * ratio).clamp(0.08, 1.5);
                                        self.canvas_dirty = true;
                                    }

                                    ui.label(
                                        RichText::new("Radius").size(11.5).color(theme::MUTED),
                                    );
                                    let mut radius = t_cur.corner_radius;
                                    if ui
                                        .add(
                                            egui::DragValue::new(&mut radius)
                                                .speed(0.005)
                                                .range(0.0..=0.35)
                                                .fixed_decimals(2),
                                        )
                                        .changed()
                                    {
                                        layer.transform_mut_for(active_target).corner_radius =
                                            radius;
                                        self.canvas_dirty = true;
                                    }

                                    ui.label(
                                        RichText::new("Opacity").size(11.5).color(theme::MUTED),
                                    );
                                    let mut opacity = t_cur.opacity;
                                    if ui
                                        .add(
                                            egui::DragValue::new(&mut opacity)
                                                .speed(0.02)
                                                .range(0.05..=1.0)
                                                .fixed_decimals(2),
                                        )
                                        .changed()
                                    {
                                        layer.transform_mut_for(active_target).opacity = opacity;
                                        self.canvas_dirty = true;
                                    }

                                    if ui.small_button("Fit Full").clicked() {
                                        *layer.transform_mut_for(active_target) =
                                            if active_target == CanvasTarget::Landscape {
                                                LayerTransform::fullscreen_stretch()
                                            } else {
                                                LayerTransform::fullscreen()
                                            };
                                        self.canvas_dirty = true;
                                    }
                                });

                                if ui.small_button("Up").on_hover_text("Bring Forward").clicked() {
                                    z_action = Some((idx, true));
                                }
                                if ui.small_button("Down").on_hover_text("Send Back").clicked() {
                                    z_action = Some((idx, false));
                                }
                                ui.separator();
                                if ui
                                    .add_enabled(
                                        self.undo_history.can_undo(),
                                        egui::Button::new("Undo").small(),
                                    )
                                    .on_hover_text("Undo last change (Alt+Z or Ctrl+Z)")
                                    .clicked()
                                {
                                    history_action = Some(false);
                                }
                                if ui
                                    .add_enabled(
                                        self.undo_history.can_redo(),
                                        egui::Button::new("Redo").small(),
                                    )
                                    .on_hover_text("Redo change (Alt+Shift+Z or Ctrl+Y)")
                                    .clicked()
                                {
                                    history_action = Some(true);
                                }
                                if let LayerKind::WebOverlay {
                                    url, width, height, ..
                                } = &layer.kind
                                {
                                    if ui
                                        .small_button("Refresh")
                                        .on_hover_text("Re-sync this web extension overlay now")
                                        .clicked()
                                    {
                                        refresh_web_id = Some(layer.id);
                                    }
                                    if ui
                                        .small_button("Live Window")
                                        .on_hover_text(
                                            "Open borderless 60 FPS overlay window for animated widgets",
                                        )
                                        .clicked()
                                    {
                                        open_web_window = Some((url.clone(), *width, *height));
                                    }
                                }
                            });
                        });
                    ui.add_space(8.0);
                }
                if let Some(id) = refresh_web_id
                    && let Some(worker) = self.web_overlay_workers.get(&id)
                {
                    worker.trigger_refresh();
                    self.toast("Refreshing web extension overlay...");
                }
                if let Some((url, w, h)) = open_web_window {
                    match launch_live_overlay_window(&url, w, h) {
                        Ok(()) => {
                            self.toast("Opened live overlay window (capture via + Add Source)");
                        }
                        Err(err) => {
                            self.capture_error = Some(err.to_string());
                        }
                    }
                }
                if let Some((idx, up)) = z_action
                    && let Some(scene) = self.scenes.get_mut(self.active_scene)
                {
                    if up {
                        scene.move_layer_up(idx);
                    } else {
                        scene.move_layer_down(idx);
                    }
                    self.canvas_dirty = true;
                }
                if let Some(is_redo) = history_action {
                    if is_redo {
                        self.perform_redo();
                    } else {
                        self.perform_undo();
                    }
                }

                // Use remaining rect BELOW the layer bar so the canvas(es) NEVER overlap it!
                let avail_rect = ui.available_rect_before_wrap();
                let avail = avail_rect.size();

                if self.effective_gaming_mode() {
                    ui.centered_and_justified(|ui| {
                        ui.vertical_centered(|ui| {
                            ui.add_space((avail.y * 0.32).max(0.0));
                            ui.label(
                                RichText::new(if self.gaming_mode {
                                    "GAMING MODE ACTIVE — PREVIEW PAUSED"
                                } else {
                                    "AUTO-GAME-FOCUS ACTIVE — PREVIEW PAUSED FOR MAX FPS"
                                })
                                .strong()
                                .size(14.0)
                                .color(theme::OK),
                            );
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(
                                    "Preview UI rendering is paused while you game (0% UI GPU steal). Stream, recording, audio & Chat HUD stay at full speed.",
                                )
                                .size(12.5)
                                .color(theme::MUTED),
                            );
                        });
                    });
                    return;
                }

                match self.effective_viewport_mode() {
                    ViewportMode::Dual => {
                        if let (Some(tex_l), Some(tex_v)) =
                            (self.compositor_tex_landscape, self.compositor_tex_vertical)
                        {
                            let gap = 16.0;
                            let hdr_h = 24.0;
                            let hdr_gap = 6.0;
                            let ([lw, lh], [vw, vh]) = layout::compute_dual_canvas_sizes(
                                [avail.x, avail.y],
                                gap,
                                hdr_h + hdr_gap,
                                self.landscape_res.aspect(),
                                9.0 / 16.0,
                            );
                            let total_w = lw + gap + vw;
                            let total_h = hdr_h + hdr_gap + lh;
                            let origin_x = avail_rect.center().x - total_w * 0.5;
                            let origin_y = avail_rect.center().y - total_h * 0.5;

                            let l_hdr = Rect::from_min_size(
                                Pos2::new(origin_x, origin_y),
                                egui::vec2(lw, hdr_h),
                            );
                            let l_rect = Rect::from_min_size(
                                Pos2::new(origin_x, origin_y + hdr_h + hdr_gap),
                                egui::vec2(lw, lh),
                            );
                            let v_x = origin_x + lw + gap;
                            let v_hdr = Rect::from_min_size(
                                Pos2::new(v_x, origin_y),
                                egui::vec2(vw, hdr_h),
                            );
                            let v_rect = Rect::from_min_size(
                                Pos2::new(v_x, origin_y + hdr_h + hdr_gap),
                                egui::vec2(vw, vh),
                            );

                            self.draw_canvas_surface(
                                ui,
                                CanvasTarget::Landscape,
                                tex_l,
                                l_hdr,
                                l_rect,
                                true,
                            );
                            self.draw_canvas_surface(
                                ui,
                                CanvasTarget::Vertical,
                                tex_v,
                                v_hdr,
                                v_rect,
                                true,
                            );
                        }
                    }
                    ViewportMode::LandscapeOnly => {
                        if let Some(tex_l) = self.compositor_tex_landscape {
                            let fitted = layout::fit_rect_preserving_aspect_ratio(
                                [avail.x, avail.y],
                                self.canvas_aspect_spring.value,
                            );
                            let canvas_rect = Rect::from_center_size(
                                avail_rect.center(),
                                egui::vec2(fitted[0], fitted[1]),
                            );
                            self.draw_canvas_surface(
                                ui,
                                CanvasTarget::Landscape,
                                tex_l,
                                Rect::NOTHING,
                                canvas_rect,
                                false,
                            );
                        }
                    }
                    ViewportMode::VerticalOnly => {
                        if let Some(tex_v) = self.compositor_tex_vertical {
                            let fitted = layout::fit_rect_preserving_aspect_ratio(
                                [avail.x, avail.y],
                                self.canvas_aspect_spring.value,
                            );
                            let canvas_rect = Rect::from_center_size(
                                avail_rect.center(),
                                egui::vec2(fitted[0], fitted[1]),
                            );
                            self.draw_canvas_surface(
                                ui,
                                CanvasTarget::Vertical,
                                tex_v,
                                Rect::NOTHING,
                                canvas_rect,
                                false,
                            );
                        }
                    }
                }

                // Native test alert overlay (obsidian monochrome pill)
                if let Some(until) = self.alert_until {
                    if Instant::now() < until {
                        let rect = ui.max_rect();
                        let banner_pos = egui::pos2(rect.center().x - 125.0, rect.top() + 34.0);
                        let banner_rect =
                            Rect::from_min_size(banner_pos, egui::vec2(250.0, 32.0));
                        ui.painter().rect_filled(
                            banner_rect,
                            8.0,
                            Color32::from_rgba_unmultiplied(14, 14, 17, 242),
                        );
                        ui.painter().rect_stroke(
                            banner_rect,
                            8.0,
                            Stroke::new(1.0, theme::ACCENT),
                            StrokeKind::Inside,
                        );
                        ui.painter().text(
                            banner_rect.center(),
                            egui::Align2::CENTER_CENTER,
                            "TEST ALERT · NEW FOLLOWER",
                            egui::FontId::monospace(12.0),
                            theme::INK,
                        );
                    } else {
                        self.alert_until = None;
                    }
                }

                // Bottom sliding confirmation tooltip (Apple 1304148941 monochrome pill)
                if let Some((msg, until)) = &self.status_toast {
                    if Instant::now() < *until {
                        let t_anim = self.toast_spring.value.clamp(0.0, 1.0);
                        let slide_y = if self.reduced_motion {
                            0.0
                        } else {
                            (1.0 - t_anim) * 14.0
                        };
                        let rect = ui.max_rect();
                        let is_saved = msg.starts_with("Saved");
                        let border_col = if is_saved { theme::OK } else { theme::LINE_STRONG };
                        let toast_w = (msg.len() as f32 * 7.2 + 36.0).clamp(280.0, 500.0);
                        let toast_rect = Rect::from_center_size(
                            egui::pos2(rect.center().x, rect.bottom() - 24.0 + slide_y),
                            egui::vec2(toast_w, 30.0),
                        );
                        ui.painter().rect_filled(
                            toast_rect,
                            10.0,
                            Color32::from_rgba_unmultiplied(14, 14, 17, (245.0 * t_anim) as u8),
                        );
                        ui.painter().rect_stroke(
                            toast_rect,
                            10.0,
                            Stroke::new(1.0, border_col),
                            StrokeKind::Inside,
                        );
                        ui.painter().text(
                            toast_rect.center(),
                            egui::Align2::CENTER_CENTER,
                            msg,
                            egui::FontId::proportional(12.5),
                            if is_saved { theme::OK } else { theme::INK },
                        );
                    } else {
                        self.status_toast = None;
                        self.toast_spring.set_target(0.0, self.reduced_motion);
                    }
                }
            });
    }
}

impl eframe::App for RustCastApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let now = Instant::now();
        if now.saturating_duration_since(self.last_fg_check) >= Duration::from_millis(250) {
            self.last_fg_check = now;
            let fg = is_current_process_foreground();
            if fg != self.app_is_foreground {
                self.app_is_foreground = fg;
                // Pause mid-round headless Chromium overlay refreshes & lower UI thread priority
                // while tabbed into Valorant so 0 CPU spikes or scheduler preemptions occur!
                self.web_overlay_game_paused
                    .store(!fg && self.auto_gaming_mode, Ordering::Release);
                set_current_thread_below_normal(!fg);
                if fg {
                    // Instant refresh when tabbing back into VantaCast
                    self.canvas_dirty = true;
                }
            }
        }
        let eff_gaming = self.effective_gaming_mode();
        let need_wgpu_out = self.needs_wgpu_output();

        self.process_global_hotkeys();
        self.drain_image_file_picker();
        self.poll_and_composite();
        self.monitor_stream_health();
        self.drain_twitch_sync();
        self.drain_twitch_login_resolve();
        self.drain_chat_events();
        if self.chat_hud.sync(&mut self.chat_hud_cfg, &self.chat_messages) {
            let _ = self.save_studio_config();
        }

        if now.saturating_duration_since(self.last_ram_tick) >= Duration::from_secs(1) {
            self.last_ram_tick = now;
            self.ram_mb = current_process_ram_mb();
        }
        let dt_secs = now.saturating_duration_since(self.last_meter_tick).as_secs_f32();
        self.last_meter_tick = now;
        if !(eff_gaming && !self.app_is_foreground) {
            let rm = self.reduced_motion;
            self.viewport_mode_spring.step(dt_secs, rm);
            self.canvas_aspect_spring.step(dt_secs, rm);
            self.add_source_open_spring.step(dt_secs, rm);
            self.add_source_tab_spring.step(dt_secs, rm);
            self.output_popover_spring.step(dt_secs, rm);
            self.output_vres_spring.step(dt_secs, rm);
            self.output_fps_spring.step(dt_secs, rm);
            self.framing_popover_spring.step(dt_secs, rm);
            self.framing_fit_spring.step(dt_secs, rm);
            self.fast_connect_spring.step(dt_secs, rm);
            self.fast_connect_tab_spring.step(dt_secs, rm);
            self.go_live_spring.step(dt_secs, rm);
            self.go_live_mode_spring.step(dt_secs, rm);
            self.hud_popover_spring.step(dt_secs, rm);
            self.locked_reject_spring.step(dt_secs, rm);
            self.toast_spring.step(dt_secs, rm);
        }
        if !eff_gaming
            && let Some(mixer) = &self.audio_mixer
        {
            for track in &mut self.audio_tracks {
                let raw = mixer.track_peak_linear(track.id);
                let target = linear_to_meter_level(raw);
                track.smoothed_meter = smooth_meter(track.smoothed_meter, target, dt_secs);
            }
            let master_target = linear_to_meter_level(mixer.master_peak_linear());
            self.master_meter = smooth_meter(self.master_meter, master_target, dt_secs);
        }

        // When hidden behind a fullscreen game on 1 monitor (`eff_gaming && !app_is_foreground`),
        // skip drawing the heavy multi-dock UI completely so VantaCast uses ~0% UI GPU!
        if eff_gaming && !self.app_is_foreground {
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(theme::BG_DEEP))
                .show(ui, |_| {});
        } else {
            // Studio Undo (Alt+Z / Ctrl+Z) & Redo (Alt+Shift+Z / Ctrl+Shift+Z / Ctrl+Y)
            // Guarded so typing inside text fields is never intercepted.
            if !ui.ctx().egui_wants_keyboard_input() {
                let (want_undo, want_redo) = ui.ctx().input(|i| {
                    let alt_z = i.modifiers.alt
                        && !i.modifiers.ctrl
                        && !i.modifiers.command
                        && !i.modifiers.shift
                        && i.key_pressed(egui::Key::Z);
                    let ctrl_z = (i.modifiers.ctrl || i.modifiers.command)
                        && !i.modifiers.alt
                        && !i.modifiers.shift
                        && i.key_pressed(egui::Key::Z);
                    let alt_shift_z = i.modifiers.alt
                        && i.modifiers.shift
                        && !i.modifiers.ctrl
                        && !i.modifiers.command
                        && i.key_pressed(egui::Key::Z);
                    let ctrl_shift_z = (i.modifiers.ctrl || i.modifiers.command)
                        && i.modifiers.shift
                        && !i.modifiers.alt
                        && i.key_pressed(egui::Key::Z);
                    let ctrl_y = (i.modifiers.ctrl || i.modifiers.command)
                        && !i.modifiers.alt
                        && i.key_pressed(egui::Key::Y);
                    (alt_z || ctrl_z, alt_shift_z || ctrl_shift_z || ctrl_y)
                });
                if want_undo {
                    self.perform_undo();
                } else if want_redo {
                    self.perform_redo();
                }
            }

            self.draw_top_bar(ui);
            self.draw_status_bar(ui);
            self.draw_creator_rail(ui);
            self.draw_obs_bottom_docks(ui);
            self.draw_viewport(ui);
            self.draw_output_popover(ui.ctx());
            self.draw_framing_popover(ui.ctx());
            self.draw_fast_connect_popover(ui.ctx());
            self.draw_hud_popover(ui.ctx());
            self.draw_privacy_popover(ui.ctx());
            self.draw_go_live_modal(ui.ctx());
            self.draw_add_source_modal(ui.ctx());
            self.draw_settings_modal(ui.ctx());
            self.draw_tikfinity_confirm_modal(ui.ctx());

            // Drag-and-drop PNG/JPG/WEBP/BMP files directly onto VantaCast to add as Image Overlay
            let dropped: Vec<PathBuf> = ui.ctx().input(|i| {
                i.raw
                    .dropped_files
                    .iter()
                    .map(|f| f.path().to_path_buf())
                    .collect()
            });
            for path in dropped {
                if connect::is_supported_image_path(&path) {
                    let _ = self.add_image_overlay_from_path(path.display().to_string());
                }
            }

            let interaction_active =
                self.dragging_layer || ui.ctx().input(|i| i.pointer.any_down());
            self.undo_history.observe(
                &self.scenes,
                self.active_scene,
                self.selected_layer_id,
                interaction_active,
            );
        }

        // Frame-paced repaints: NEVER busy-spin uncapped on Mailbox/unlocked swapchains!
        if !eff_gaming {
            self.bg_zero_hz_sleep.store(false, Ordering::Release);
            if self.is_capturing()
                || self.is_output_active()
                || self.dragging_layer
                || self.thumb_rx.is_some()
                || self.has_active_animations()
            {
                ui.ctx().request_repaint_after(Duration::from_millis(16));
            } else {
                // Gentle 20 Hz UI tick when idle (smooth VU audio meters + <1% CPU)
                ui.ctx().request_repaint_after(Duration::from_millis(50));
            }
        } else if need_wgpu_out || self.thumb_rx.is_some() || self.has_active_animations() {
            self.bg_zero_hz_sleep.store(false, Ordering::Release);
            let wake_ms = if self.output_fps <= 30
                && !self.has_active_animations()
                && self.thumb_rx.is_none()
            {
                32
            } else {
                16
            };
            ui.ctx().request_repaint_after(Duration::from_millis(wake_ms));
        } else if !self.app_is_foreground {
            if self.chat_hud_cfg.enabled {
                // Floating Chat HUD enabled: light 1 Hz chat sync tick only
                self.bg_zero_hz_sleep.store(false, Ordering::Release);
                ui.ctx().request_repaint_after(Duration::from_millis(1000));
            } else {
                // TRUE 0.00 Hz ZERO-PRESENT SLEEP BEHIND VALORANT:
                // Literally ZERO wgpu SwapChain::Present() calls while in-game!
                // Pure-Win32 `rustcast-bg-wake` + `GlobalHotkeyListener` wake UI on Alt-Tab or hotkey.
                self.bg_zero_hz_sleep.store(true, Ordering::Release);
            }
        } else {
            self.bg_zero_hz_sleep.store(false, Ordering::Release);
            // Gaming Mode foreground idle: wake every 250ms only for hotkeys/chat (~0.0% CPU/GPU)
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }
    }
}

impl Drop for RustCastApp {
    fn drop(&mut self) {
        self.bg_watcher_stop.store(true, Ordering::Release);
        if let Some(h) = self.bg_watcher_handle.take() {
            let _ = h.join();
        }
        let _ = self.save_studio_config();
        for (_, w) in self.web_overlay_workers.drain() {
            w.stop();
        }
        self.stop_stream();
        self.stop_recording();
        self.stop_replay_buffer_discard();
        self.stop_capture();
        self.audio_mixer = None;
        self.audio_tracks.clear();
    }
}
