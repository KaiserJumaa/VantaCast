//! Main RustCast hybrid desktop UI:
//! - Multi-layer wgpu WGSL GPU scene compositor (16:9 + 9:16 vertical)
//! - Display Capture + individual Game/Window Capture + Image Overlays
//! - Interactive canvas layer selection, drag-to-move, scale & corner radius controls
//! - Live Windows WASAPI multi-track audio mixer (multiple outputs + multiple mics)
//! - Gaming Mode (0% UI GPU preview pause) + Collapsible Creator/Chat rail

mod ui_add_source;
mod ui_broadcast;
mod ui_docks;
mod ui_popovers;
mod ui_privacy;
mod ui_rail;
mod ui_settings;
mod ui_top_bar;

use crate::alerts::{
    ALERT_OVERLAY_LAYER_ID, ActivityFilter, AlertTickUpdate, StreamAlertQueue, alert_dest_rect,
    is_viewer_interaction, render_text_overlay_rgba,
};
use crate::chat_overlay::ChatOverlayHud;
use crate::config::{
    AlertSoundConfig, AlertSoundRouting, BroadcastInfo, ChatHudConfig, LocalSecretVault,
    SavedAudioTrack, SavedStreamTarget, StudioConfig, default_recordings_dir,
};
use crate::connect;
use crate::history::{StudioSnapshot, UndoHistory};
use crate::hotkeys::{
    GlobalHotkeyListener, HotkeyAction, current_process_ram_mb, is_current_process_foreground,
    set_current_thread_below_normal,
};
use crate::icons::IconKind;
use crate::motion::{Spring1D, SpringConfig, os_prefers_reduced_motion};
use crate::privacy::{PrivacyShieldConfig, load_privacy_media_frames};
use crate::widgets;
use crate::{layout, theme};
use eframe::egui::{
    self, Color32, ColorImage, CornerRadius, Pos2, Rect, RichText, Stroke, StrokeKind,
    TextureHandle, TextureId, TextureOptions,
};
use eframe::egui_wgpu::{RenderState, wgpu};
use rustcast_audio::{
    AudioDeviceInfo, AudioDeviceKind, AudioMixer, decode_audio_file_to_48k_stereo,
    linear_to_meter_level, list_devices, play_pcm_on_default_output, smooth_meter,
    synthesize_default_chime,
};
use rustcast_capture::{
    CaptureSession, ThumbnailImage, WindowTarget, capture_monitor_thumbnail,
    capture_window_thumbnail, list_monitors, list_windows,
};
use rustcast_chat::{
    ActivityKind, ChatEvent, ChatPlatform, DEFAULT_TIKFINITY_WS_URL, PlatformConnectionState,
    TwitchAuthFlowUpdate, TwitchBroadcastUpdate, TwitchFollowAlertState, TwitchOAuthGrant,
    TwitchSyncResult, UnifiedActivityEvent, UnifiedChatManager, UnifiedChatMessage,
    refresh_twitch_oauth_token, resolve_twitch_login_from_token, run_twitch_oauth_flow,
    sync_twitch_broadcast_info,
};
use rustcast_compositor::{GpuCompositor, Nv12CanvasReadback};
use rustcast_core::{
    CanvasPreset, CanvasTarget, CaptureSource, FrameConsumer, LandscapeResolution,
    LatestFrameMailbox, Layer, LayerFitMode, LayerKind, LayerTransform, MasterClock,
    PipelineMetrics, Scene, VerticalResolution,
};
use rustcast_encode::{
    GpuOverlaySpec, GpuOverlayUpload, GpuPrivacyFrame, GpuVideoRect, Mp4EncoderConfig,
    detect_hardware_h264_encoder,
};
use rustcast_extensions::{WebOverlayFrame, WebOverlayWorker, launch_live_overlay_window};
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
pub(super) enum AlertSoundSlot {
    Default,
    Follow,
    Sub,
    GiftDonation,
}

type AlertSoundDecodeMsg = (String, Result<Arc<[f32]>, String>, bool, ActivityKind);
type PrivacyMediaLoadMsg = (String, Result<Vec<GpuPrivacyFrame>, String>);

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
    Text,
}

impl AddSourceTab {
    const fn index(self) -> usize {
        match self {
            Self::Capture => 0,
            Self::WebOverlay => 1,
            Self::Image => 2,
            Self::Text => 3,
        }
    }

    const fn from_index(idx: usize) -> Self {
        match idx {
            1 => Self::WebOverlay,
            2 => Self::Image,
            3 => Self::Text,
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
    capture_error_is_critical: bool,
    capture_error_at: Option<Instant>,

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
    updater: crate::updater::UpdateController,

    // OBS-style Scenes & Layers
    scenes: Vec<Scene>,
    active_scene: usize,
    selected_layer_id: Option<u64>,
    source_drag_id: Option<u64>,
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
    text_overlay_draft: String,
    text_overlay_font_size: u32,
    text_overlay_color: [u8; 3],
    text_overlay_shadow: bool,
    text_overlay_bg_box: bool,
    ext_name_draft: String,
    ext_url_draft: String,
    ext_width_draft: u32,
    ext_height_draft: u32,
    ext_refresh_draft: u32,
    source_thumbs: HashMap<ThumbKey, Option<TextureHandle>>,
    thumb_rx: Option<Receiver<(ThumbKey, Option<ThumbnailImage>)>>,
    web_overlay_workers: HashMap<u64, WebOverlayWorker>,
    web_overlay_tx: Sender<WebOverlayFrame>,
    web_overlay_rx: Receiver<WebOverlayFrame>,
    /// Shared flag that pauses periodic headless Chromium refreshes while tabbed into a game.
    web_overlay_game_paused: Arc<AtomicBool>,
    /// Atomic wake flag set when any WebOverlay frame finishes rendering during 0.00 Hz sleep.
    web_overlay_pending: Arc<AtomicBool>,
    /// Per-layer loading / error status shown inside placeholder boxes before first frame arrives.
    web_overlay_status: HashMap<u64, String>,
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
    privacy_shield: PrivacyShieldConfig,
    privacy_add_draft: String,
    show_privacy_popover: bool,
    privacy_media_frames: Vec<GpuPrivacyFrame>,
    privacy_media_preview_tex: Option<TextureHandle>,
    privacy_media_picker_rx: Option<Receiver<Option<String>>>,
    privacy_media_load_rx: Option<Receiver<PrivacyMediaLoadMsg>>,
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
    twitch_refresh_token: String,
    twitch_oauth_flow_rx: Option<Receiver<TwitchAuthFlowUpdate>>,
    twitch_oauth_flow_cancel: Option<Arc<AtomicBool>>,
    twitch_token_refresh_rx: Option<Receiver<Result<TwitchOAuthGrant, String>>>,
    twitch_refresh_attempted: bool,
    tiktok_bridge_draft: String,
    youtube_channel_draft: String,
    kick_channel_draft: String,
    show_tikfinity_confirm_modal: bool,
    activities: Vec<UnifiedActivityEvent>,
    activity_filter: ActivityFilter,
    alert_queue: StreamAlertQueue,
    alert_preview_tex: Option<TextureHandle>,
    alert_sound_cfg: AlertSoundConfig,
    show_alert_sound_popover: bool,
    alert_sound_popover_anchor: Pos2,
    alert_sound_cache: HashMap<String, Arc<[f32]>>,
    alert_sound_picker_rx: Option<Receiver<(AlertSoundSlot, Option<String>)>>,
    alert_sound_decode_rx: Option<Receiver<AlertSoundDecodeMsg>>,
    test_alert_cycle: usize,
    chat_messages: Vec<UnifiedChatMessage>,
    chat_message_times: Vec<Instant>,
    chat_draft: String,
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
        let fallback_vault = if saved_cfg.is_none() {
            LocalSecretVault::load_default()
        } else {
            None
        };
        let stream_targets: Vec<StreamTarget> = match &saved_cfg {
            Some(cfg) if !cfg.stream_targets.is_empty() => cfg
                .stream_targets
                .iter()
                .cloned()
                .map(SavedStreamTarget::into_target)
                .collect(),
            _ => {
                let mut targets = default_targets;
                if let Some(vault) = &fallback_vault {
                    for t in &mut targets {
                        let plat = match t.platform {
                            StreamPlatform::Twitch => "twitch",
                            StreamPlatform::TikTok => "tiktok",
                            StreamPlatform::YouTube => "youtube",
                            StreamPlatform::Kick => "kick",
                            StreamPlatform::Custom => "custom",
                        };
                        if let Some(k) = vault
                            .stream_keys
                            .get(&t.id)
                            .or_else(|| vault.platform_stream_keys.get(plat))
                        {
                            t.stream_key = k.clone();
                        }
                    }
                }
                targets
            }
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
            .or_else(|| fallback_vault.as_ref().map(|v| v.twitch_channel.clone()))
            .unwrap_or_default();
        let twitch_username_draft = saved_cfg
            .as_ref()
            .map(|c| c.twitch_username.clone())
            .or_else(|| fallback_vault.as_ref().map(|v| v.twitch_username.clone()))
            .unwrap_or_default();
        let twitch_oauth_draft = saved_cfg
            .as_ref()
            .map(|c| c.twitch_oauth.clone())
            .or_else(|| fallback_vault.as_ref().map(|v| v.twitch_oauth.clone()))
            .unwrap_or_default();
        let twitch_refresh_token = saved_cfg
            .as_ref()
            .map(|c| c.twitch_refresh_token.clone())
            .or_else(|| fallback_vault.as_ref().map(|v| v.twitch_refresh_token.clone()))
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
            capture_error_is_critical: capture_error.is_some(),
            capture_error_at: capture_error.as_ref().map(|_| Instant::now()),
            capture_error,
            gaming_mode: false,
            auto_gaming_mode,
            app_is_foreground: true,
            last_fg_check: Instant::now(),
            bg_zero_hz_sleep: Arc::new(AtomicBool::new(false)),
            bg_watcher_stop: Arc::new(AtomicBool::new(false)),
            bg_watcher_handle: None,
            show_creator_rail,
            updater: crate::updater::UpdateController::new(),
            undo_history: UndoHistory::new(StudioSnapshot {
                scenes: scenes.clone(),
                active_scene,
                selected_layer_id,
            }),
            scenes,
            active_scene,
            selected_layer_id,
            source_drag_id: None,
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
            text_overlay_draft: String::new(),
            text_overlay_font_size: 52,
            text_overlay_color: [248, 248, 252],
            text_overlay_shadow: true,
            text_overlay_bg_box: false,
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
            web_overlay_pending: Arc::new(AtomicBool::new(false)),
            web_overlay_status: HashMap::new(),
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
            privacy_shield: saved_cfg
                .as_ref()
                .map(|c| {
                    PrivacyShieldConfig::from_saved(
                        c.privacy_shield_enabled,
                        &c.privacy_shield_game,
                        c.privacy_shield_allowed.clone(),
                        c.privacy_screen_path.clone(),
                    )
                })
                .unwrap_or_default(),
            privacy_add_draft: String::new(),
            show_privacy_popover: false,
            privacy_media_frames: Vec::new(),
            privacy_media_preview_tex: None,
            privacy_media_picker_rx: None,
            privacy_media_load_rx: None,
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
            twitch_refresh_token,
            twitch_oauth_flow_rx: None,
            twitch_oauth_flow_cancel: None,
            twitch_token_refresh_rx: None,
            twitch_refresh_attempted: false,
            tiktok_bridge_draft,
            youtube_channel_draft,
            kick_channel_draft,
            show_tikfinity_confirm_modal: false,
            activities: Vec::new(),
            activity_filter: ActivityFilter::All,
            alert_queue: StreamAlertQueue::new(
                saved_cfg
                    .as_ref()
                    .map(|c| c.on_stream_alerts)
                    .unwrap_or(true),
            ),
            alert_preview_tex: None,
            alert_sound_cfg: saved_cfg
                .as_ref()
                .map(|c| c.alert_sound.clone())
                .unwrap_or_default(),
            show_alert_sound_popover: false,
            alert_sound_popover_anchor: Pos2::new(980.0, 96.0),
            alert_sound_cache: HashMap::new(),
            alert_sound_picker_rx: None,
            alert_sound_decode_rx: None,
            test_alert_cycle: 0,
            chat_messages: vec![UnifiedChatMessage {
                platform: ChatPlatform::System,
                author: "VantaCast".to_owned(),
                author_rgb: [245, 245, 247],
                badges: Vec::new(),
                body: "Unified Twitch + TikTok + YouTube + Kick live chat ready. Click Link to join any channel, or click + in Sources to import a Valorant Rank Overlay / Browser Source URL.".to_owned(),
                emotes: Vec::new(),
            }],
            chat_message_times: vec![Instant::now()],
            chat_draft: String::new(),
        };

        // Reload saved ImageOverlay textures & start saved WebOverlay workers
        app.reload_saved_static_layers();
        app.sync_scene_web_overlays();
        if !app.privacy_shield.media_path.trim().is_empty() {
            let p = app.privacy_shield.media_path.clone();
            app.spawn_privacy_media_loader(p);
        }
        // Check GitHub Releases once on launch (silent if up-to-date; prompts with changelog if newer build exists)
        app.updater.start_check_on_launch();

        // Pure-Win32 0%-GPU background watcher: lets VantaCast drop to TRUE 0.00 Hz SwapChain
        // Presents while tabbed into Valorant (even with Chat HUD & On-Stream Alerts ON!),
        // waking the UI ONLY on Alt-Tab back OR when a real viewer chat/follow/sub event arrives!
        {
            let sleep_flag = Arc::clone(&app.bg_zero_hz_sleep);
            let stop_flag = Arc::clone(&app.bg_watcher_stop);
            let chat_pending = app.chat_manager.pending_events_flag();
            let web_pending = Arc::clone(&app.web_overlay_pending);
            let wake_ctx = cc.egui_ctx.clone();
            app.bg_watcher_handle = thread::Builder::new()
                .name("rustcast-bg-wake".to_owned())
                .spawn(move || {
                    set_current_thread_below_normal(true);
                    while !stop_flag.load(Ordering::Acquire) {
                        thread::sleep(Duration::from_millis(160));
                        if sleep_flag.load(Ordering::Acquire)
                            && (is_current_process_foreground()
                                || chat_pending.load(Ordering::Acquire)
                                || web_pending.load(Ordering::Acquire))
                        {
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
        // Silently renew saved Twitch Auth in background if we have a DPAPI-stored refresh token
        if !app.twitch_refresh_token.trim().is_empty() {
            app.trigger_twitch_token_refresh();
        }

        app
    }

    fn upload_text_layer(
        &mut self,
        layer_id: u64,
        text: &str,
        font_size: u32,
        color: [u8; 3],
        shadow: bool,
        background_box: bool,
    ) -> [u32; 2] {
        let upload = render_text_overlay_rgba(
            layer_id,
            text,
            font_size,
            color,
            shadow,
            background_box,
        );
        let dims = [upload.width, upload.height];
        if let (Some(state), Some(comp)) = (&self.wgpu_state, &mut self.compositor) {
            comp.upload_layer_rgba(
                &state.device,
                &state.queue,
                layer_id,
                upload.width,
                upload.height,
                &upload.rgba,
            );
        }
        self.push_overlay_to_gpu_streams(&upload);
        self.overlay_pixel_cache.insert(layer_id, upload);
        dims
    }

    fn reload_saved_static_layers(&mut self) {
        let mut uploaded_ids = Vec::new();
        if let (Some(state), Some(comp)) = (&self.wgpu_state, &mut self.compositor) {
            for scene in &self.scenes {
                for layer in &scene.layers {
                    match &layer.kind {
                        LayerKind::ImageOverlay { path } => {
                            if let Ok((w, h, rgba)) = comp.load_image_layer_rgba(
                                &state.device,
                                &state.queue,
                                layer.id,
                                Path::new(path),
                            ) {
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
                        LayerKind::TextOverlay {
                            text,
                            font_size,
                            color,
                            shadow,
                            background_box,
                        } => {
                            let upload = render_text_overlay_rgba(
                                layer.id,
                                text,
                                *font_size,
                                *color,
                                *shadow,
                                *background_box,
                            );
                            comp.upload_layer_rgba(
                                &state.device,
                                &state.queue,
                                layer.id,
                                upload.width,
                                upload.height,
                                &upload.rgba,
                            );
                            self.overlay_pixel_cache.insert(layer.id, upload);
                            uploaded_ids.push(layer.id);
                        }
                        _ => {}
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
            twitch_refresh_token: self.twitch_refresh_token.clone(),
            tiktok_ws_relay: self.tiktok_bridge_draft.clone(),
            youtube_channel: self.youtube_channel_draft.clone(),
            kick_channel: self.kick_channel_draft.clone(),
            auto_connect_chat: self.auto_connect_chat,
            reduced_motion: self.reduced_motion,
            auto_gaming_mode: self.auto_gaming_mode,
            chat_hud: self.chat_hud_cfg.clone(),
            privacy_shield_enabled: self.privacy_shield.enabled,
            privacy_shield_game: self
                .privacy_shield
                .allowed_sources
                .first()
                .cloned()
                .unwrap_or_else(|| "VALORANT".to_owned()),
            privacy_shield_allowed: self.privacy_shield.allowed_sources.clone(),
            privacy_screen_path: self.privacy_shield.media_path.clone(),
            on_stream_alerts: self.alert_queue.is_enabled(),
            alert_sound: self.alert_sound_cfg.clone(),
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
                self.clear_capture_error();
            }
            Err(err) => {
                self.set_capture_notice(err.to_string(), true);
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
        let mut fullscreen_window_target: Option<(isize, String)> = None;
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
                    fullscreen_window_target = None;
                    primary_capture = self
                        .active_captures
                        .get(&layer.id)
                        .map(|c| c.consumer.clone());
                    primary_transform = tf;
                }
                LayerKind::WindowCapture { hwnd, title } => {
                    if let Some(cap) = self.active_captures.get(&layer.id) {
                        dxgi_monitor_index = None;
                        fullscreen_window_target = Some((*hwnd, title.clone()));
                        primary_capture = Some(cap.consumer.clone());
                        primary_transform = tf;
                    }
                }
                LayerKind::ImageOverlay { .. }
                | LayerKind::TextOverlay { .. }
                | LayerKind::WebOverlay { .. } => {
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

        if let Some(alert_spec) = self
            .alert_queue
            .active_vpe_spec([out_w, out_h], !self.app_is_foreground)
        {
            overlays.push(alert_spec);
        }

        GpuDirectSceneState {
            primary_capture,
            dxgi_monitor_index,
            fullscreen_window_target,
            privacy_shield_enabled: self.privacy_shield.enabled,
            privacy_shield_allowed: self.privacy_shield.allowed_sources.clone(),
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
        let mut cached_overlays: Vec<GpuOverlayUpload> =
            self.overlay_pixel_cache.values().cloned().collect();
        if let Some(active_alert) = self.alert_queue.active_upload() {
            cached_overlays.push(active_alert.clone());
        }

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
                    if session.is_gpu_direct() && !self.privacy_media_frames.is_empty() {
                        session.set_gpu_privacy_media(self.privacy_media_frames.clone());
                    }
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
                    self.set_capture_notice(format!("16:9 stream start failed: {err}"), true);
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
                    if session.is_gpu_direct() && !self.privacy_media_frames.is_empty() {
                        session.set_gpu_privacy_media(self.privacy_media_frames.clone());
                    }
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
                    self.set_capture_notice(
                        format!("9:16 vertical stream start failed: {err}"),
                        true,
                    );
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
                    self.set_capture_notice(err.to_string(), true);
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
        let mut cached_overlays: Vec<GpuOverlayUpload> =
            self.overlay_pixel_cache.values().cloned().collect();
        if let Some(active_alert) = self.alert_queue.active_upload() {
            cached_overlays.push(active_alert.clone());
        }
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
                self.set_capture_notice(format!("Private test stream failed: {err}"), true);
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

    fn set_capture_notice(&mut self, msg: impl Into<String>, critical: bool) {
        self.capture_error = Some(msg.into());
        self.capture_error_is_critical = critical;
        self.capture_error_at = Some(Instant::now());
    }

    fn clear_capture_error(&mut self) {
        self.capture_error = None;
        self.capture_error_is_critical = false;
        self.capture_error_at = None;
    }

    fn remove_layer_by_id(&mut self, layer_id: u64) {
        if let Some(scene) = self.scenes.get_mut(self.active_scene) {
            scene.layers.retain(|l| l.id != layer_id);
            if let Some(comp) = &mut self.compositor {
                comp.remove_layer_texture(layer_id);
            }
            self.overlay_pixel_cache.remove(&layer_id);
            if let Some(s) = &self.stream_session_landscape {
                s.remove_gpu_overlay(layer_id);
            }
            if let Some(s) = &self.stream_session_vertical {
                s.remove_gpu_overlay(layer_id);
            }
            if self.selected_layer_id == Some(layer_id) {
                self.selected_layer_id = scene.layers.last().map(|l| l.id);
            }
            self.canvas_dirty = true;
        }
    }

    fn clear_active_alert_overlay(&mut self) {
        self.alert_preview_tex = None;
        if let Some(s) = &self.stream_session_landscape {
            s.remove_gpu_overlay(ALERT_OVERLAY_LAYER_ID);
        }
        if let Some(s) = &self.stream_session_vertical {
            s.remove_gpu_overlay(ALERT_OVERLAY_LAYER_ID);
        }
        self.sync_gpu_direct_streams();
    }

    pub(super) fn open_privacy_media_picker(&mut self) {
        if self.privacy_media_picker_rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.privacy_media_picker_rx = Some(rx);
        let _ = thread::Builder::new()
            .name("vantacast-privacy-picker".to_owned())
            .spawn(move || {
                let picked = connect::pick_privacy_media_file_dialog();
                let _ = tx.send(picked);
            });
    }

    pub(super) fn spawn_privacy_media_loader(&mut self, path: String) {
        let (tx, rx) = mpsc::channel();
        self.privacy_media_load_rx = Some(rx);
        let _ = thread::Builder::new()
            .name("vantacast-privacy-decode".to_owned())
            .spawn(move || {
                let res = load_privacy_media_frames(Path::new(&path));
                let _ = tx.send((path, res));
            });
    }

    pub(super) fn clear_privacy_media(&mut self) {
        self.privacy_shield.media_path.clear();
        self.privacy_media_frames.clear();
        self.privacy_media_preview_tex = None;
        if let Some(s) = &self.stream_session_landscape {
            s.set_gpu_privacy_media(Vec::new());
        }
        if let Some(s) = &self.stream_session_vertical {
            s.set_gpu_privacy_media(Vec::new());
        }
        let _ = self.save_studio_config();
        self.toast("Privacy screen reset to built-in obsidian shield");
    }

    fn drain_privacy_media_workers(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.privacy_media_picker_rx {
            match rx.try_recv() {
                Ok(picked) => {
                    self.privacy_media_picker_rx = None;
                    if let Some(path) = picked {
                        self.privacy_shield.media_path = path.clone();
                        let _ = self.save_studio_config();
                        self.toast("Loading custom privacy screen...");
                        self.spawn_privacy_media_loader(path);
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.privacy_media_picker_rx = None;
                }
            }
        }

        if let Some(rx) = &self.privacy_media_load_rx {
            match rx.try_recv() {
                Ok((path, res)) => {
                    self.privacy_media_load_rx = None;
                    match res {
                        Ok(frames) => {
                            if let Some(first) = frames.first() {
                                let img = ColorImage::from_rgba_unmultiplied(
                                    [first.width as usize, first.height as usize],
                                    &first.rgba,
                                );
                                self.privacy_media_preview_tex = Some(ctx.load_texture(
                                    "privacy_media_preview",
                                    img,
                                    TextureOptions::LINEAR,
                                ));
                            }
                            let frame_count = frames.len();
                            self.privacy_media_frames = frames;
                            if let Some(s) = &self.stream_session_landscape {
                                s.set_gpu_privacy_media(self.privacy_media_frames.clone());
                            }
                            if let Some(s) = &self.stream_session_vertical {
                                s.set_gpu_privacy_media(self.privacy_media_frames.clone());
                            }
                            let fname = Path::new(&path)
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or(&path);
                            if frame_count > 1 {
                                self.toast(format!(
                                    "Privacy screen set to {fname} ({frame_count}-frame GIF, 0% in-game cost)"
                                ));
                            } else {
                                self.toast(format!(
                                    "Privacy screen set to {fname} (0% in-game cost)"
                                ));
                            }
                        }
                        Err(err) => {
                            self.toast(format!("Privacy media error: {err}"));
                        }
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.privacy_media_load_rx = None;
                }
            }
        }
    }

    pub(super) fn open_alert_sound_picker(&mut self, slot: AlertSoundSlot) {
        if self.alert_sound_picker_rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.alert_sound_picker_rx = Some(rx);
        let _ = thread::Builder::new()
            .name("vantacast-audio-picker".to_owned())
            .spawn(move || {
                let picked = connect::pick_audio_file_dialog();
                let _ = tx.send((slot, picked));
            });
    }

    pub(super) fn play_alert_sound_for(&mut self, kind: ActivityKind, force_play: bool) {
        if (!force_play && !self.alert_sound_cfg.enabled)
            || self.alert_sound_cfg.volume <= 0.001
        {
            return;
        }
        if let Some(path) = self.alert_sound_cfg.custom_path_for(kind).map(str::to_owned) {
            if let Some(pcm) = self.alert_sound_cache.get(&path) {
                self.dispatch_alert_pcm(Arc::clone(pcm));
                return;
            }
            // Decode custom .mp3/.wav on a short-lived background thread so gameplay/UI never hitches
            let (tx, rx) = mpsc::channel();
            self.alert_sound_decode_rx = Some(rx);
            let _ = thread::Builder::new()
                .name("vantacast-sfx-decode".to_owned())
                .spawn(move || {
                    let res = decode_audio_file_to_48k_stereo(std::path::Path::new(&path))
                        .map_err(|e| e.to_string());
                    let _ = tx.send((path, res, true, kind));
                });
            return;
        }
        let pcm = self.cached_default_chime(kind);
        self.dispatch_alert_pcm(pcm);
    }

    fn cached_default_chime(&mut self, kind: ActivityKind) -> Arc<[f32]> {
        let tone = AlertSoundConfig::default_tone_for(kind);
        let key = format!("__builtin_{tone:?}");
        if let Some(pcm) = self.alert_sound_cache.get(&key) {
            return Arc::clone(pcm);
        }
        let pcm = synthesize_default_chime(tone);
        self.alert_sound_cache.insert(key, Arc::clone(&pcm));
        pcm
    }

    fn dispatch_alert_pcm(&self, pcm: Arc<[f32]>) {
        let vol = self.alert_sound_cfg.volume.clamp(0.0, 1.5);
        match self.alert_sound_cfg.routing {
            AlertSoundRouting::HeadphonesAndStream => {
                play_pcm_on_default_output(Arc::clone(&pcm), vol);
                if let Some(mixer) = &self.audio_mixer {
                    mixer.play_oneshot(pcm, vol);
                }
            }
            AlertSoundRouting::StreamOnly => {
                if let Some(mixer) = &self.audio_mixer {
                    mixer.play_oneshot(pcm, vol);
                }
            }
            AlertSoundRouting::HeadphonesOnly => {
                play_pcm_on_default_output(pcm, vol);
            }
        }
    }

    fn drain_alert_sound_workers(&mut self) {
        if let Some(rx) = &self.alert_sound_picker_rx {
            match rx.try_recv() {
                Ok((slot, picked)) => {
                    self.alert_sound_picker_rx = None;
                    if let Some(path) = picked {
                        let preview_kind = match slot {
                            AlertSoundSlot::Default => {
                                self.alert_sound_cfg.default_sound_path = path.clone();
                                ActivityKind::Follow
                            }
                            AlertSoundSlot::Follow => {
                                self.alert_sound_cfg.follow_sound_path = path.clone();
                                ActivityKind::Follow
                            }
                            AlertSoundSlot::Sub => {
                                self.alert_sound_cfg.sub_sound_path = path.clone();
                                ActivityKind::Sub
                            }
                            AlertSoundSlot::GiftDonation => {
                                self.alert_sound_cfg.gift_donation_sound_path = path.clone();
                                ActivityKind::Bits
                            }
                        };
                        self.alert_sound_cache.remove(&path);
                        let _ = self.save_studio_config();
                        let fname = std::path::Path::new(&path)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or(&path)
                            .to_owned();
                        self.toast(format!("Alert sound set to {fname}"));
                        self.play_alert_sound_for(preview_kind, true);
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.alert_sound_picker_rx = None;
                }
            }
        }

        if let Some(rx) = &self.alert_sound_decode_rx {
            match rx.try_recv() {
                Ok((path, res, should_play, fallback_kind)) => {
                    self.alert_sound_decode_rx = None;
                    match res {
                        Ok(pcm) => {
                            self.alert_sound_cache.insert(path, Arc::clone(&pcm));
                            if should_play {
                                self.dispatch_alert_pcm(pcm);
                            }
                        }
                        Err(err) => {
                            self.toast(format!("Could not decode alert sound ({err}) - using chime"));
                            if should_play {
                                let chime = self.cached_default_chime(fallback_kind);
                                self.dispatch_alert_pcm(chime);
                            }
                        }
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.alert_sound_decode_rx = None;
                }
            }
        }
    }

    fn tick_stream_alerts(&mut self, ctx: &egui::Context) {
        match self.alert_queue.tick(Instant::now()) {
            AlertTickUpdate::None => {}
            AlertTickUpdate::Activated { kind, upload } => {
                self.push_overlay_to_gpu_streams(&upload);
                let img = ColorImage::from_rgba_unmultiplied(
                    [upload.width as usize, upload.height as usize],
                    &upload.rgba,
                );
                self.alert_preview_tex = Some(ctx.load_texture(
                    "active_stream_alert_banner",
                    img,
                    TextureOptions::LINEAR,
                ));
                self.sync_gpu_direct_streams();
                self.play_alert_sound_for(kind, false);
            }
            AlertTickUpdate::OpacityChanged => {
                self.sync_gpu_direct_streams();
            }
            AlertTickUpdate::Cleared => {
                self.clear_active_alert_overlay();
            }
        }
    }

    fn push_activity(&mut self, ev: UnifiedActivityEvent) {
        // Keep the Creator Alerts/Activity Feed 100% pure viewer interactions (Follows, Subs,
        // Gift Subs, Bits, Donations, TikTok Gifts, Raids) — internal system status events
        // never pollute viewer alerts!
        if !is_viewer_interaction(&ev) {
            return;
        }
        if !self.alert_queue.is_enabled() {
            // In Feed Only mode, still play alert sounds immediately if Alert Sounds are enabled!
            self.play_alert_sound_for(ev.kind, false);
        }
        self.alert_queue.enqueue(ev.clone());
        self.activities.insert(0, ev);
        if self.activities.len() > 50 {
            self.activities.truncate(50);
        }
    }

    fn push_chat_message(&mut self, msg: UnifiedChatMessage) {
        self.chat_messages.push(msg);
        self.chat_message_times.push(Instant::now());
        if self.chat_messages.len() > 250 {
            let drain = self.chat_messages.len() - 250;
            self.chat_messages.drain(0..drain);
            if self.chat_message_times.len() >= drain {
                self.chat_message_times.drain(0..drain);
            }
        }
    }

    /// Starts a fresh, single-use 1-click Twitch OAuth flow (opens browser + receives token
    /// automatically with zero copy/pasting and saves both access + refresh tokens encrypted).
    pub(super) fn start_twitch_oauth_flow(&mut self) {
        if let Some(prev) = self.twitch_oauth_flow_cancel.take() {
            prev.store(true, Ordering::Release);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        self.twitch_oauth_flow_cancel = Some(Arc::clone(&cancel));
        self.twitch_oauth_flow_rx = Some(rx);
        self.toast("Starting 1-click Twitch Auth — click Authorize in your browser...");
        let _ = thread::Builder::new()
            .name("vantacast-twitch-oauth".to_owned())
            .spawn(move || {
                run_twitch_oauth_flow(tx, cancel);
            });
    }

    pub(super) fn is_twitch_oauth_flow_active(&self) -> bool {
        self.twitch_oauth_flow_rx.is_some()
    }

    fn apply_twitch_oauth_grant(&mut self, grant: TwitchOAuthGrant, silent: bool) {
        let normalized = connect::normalize_twitch_oauth_token(&grant.access_token)
            .unwrap_or_else(|| format!("oauth:{}", grant.access_token.trim()));
        self.twitch_oauth_draft = normalized;
        if let Some(rt) = grant.refresh_token
            && !rt.trim().is_empty()
        {
            self.twitch_refresh_token = rt.trim().to_owned();
        }
        if let Some(user) = grant.username {
            if self.twitch_channel_draft.trim().is_empty() {
                self.twitch_channel_draft = user.clone();
            }
            if self.twitch_username_draft.trim().is_empty() {
                self.twitch_username_draft = user;
            }
        }
        self.auto_connect_chat = true;
        self.twitch_refresh_attempted = false;

        if !self.twitch_channel_draft.trim().is_empty() {
            if self.twitch_username_draft.trim().is_empty() {
                self.twitch_username_draft = self.twitch_channel_draft.clone();
            }
            let _ = self.chat_manager.connect_twitch(
                &self.twitch_channel_draft,
                Some(&self.twitch_username_draft),
                Some(&self.twitch_oauth_draft),
            );
        } else {
            self.trigger_twitch_login_resolve();
        }
        let _ = self.save_studio_config();
        if !silent {
            self.toast("Twitch Auth connected & saved securely (auto-renews automatically)");
        }
    }

    fn drain_twitch_oauth_flow(&mut self) {
        let mut updates = Vec::new();
        let mut disconnected = false;
        if let Some(rx) = &self.twitch_oauth_flow_rx {
            loop {
                match rx.try_recv() {
                    Ok(u) => updates.push(u),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        let mut finished = disconnected;
        for u in updates {
            match u {
                TwitchAuthFlowUpdate::OpenedBrowser { auth_url } => {
                    match connect::open_url_in_browser(&auth_url) {
                        Ok(()) => {
                            self.toast(
                                "Opened Twitch Auth in browser — click Authorize and VantaCast will connect automatically",
                            );
                        }
                        Err(e) => {
                            self.toast(e);
                            finished = true;
                        }
                    }
                }
                TwitchAuthFlowUpdate::Authorized(grant) => {
                    self.apply_twitch_oauth_grant(grant, false);
                    finished = true;
                }
                TwitchAuthFlowUpdate::Failed(msg) => {
                    if msg.contains("auth service") || msg.contains("workflow") {
                        let _ = connect::open_url_in_browser(connect::TWITCH_CHAT_OAUTH_URL);
                        self.toast(format!(
                            "{msg} — opened twitchtokengenerator.com so you can copy & Paste Token"
                        ));
                    } else {
                        self.toast(format!("Twitch Auth: {msg}"));
                    }
                    finished = true;
                }
            }
        }
        if finished {
            self.twitch_oauth_flow_rx = None;
            self.twitch_oauth_flow_cancel = None;
        }
    }

    fn trigger_twitch_token_refresh(&mut self) {
        if self.twitch_token_refresh_rx.is_some() || self.twitch_refresh_token.trim().is_empty() {
            return;
        }
        self.twitch_refresh_attempted = true;
        let rt = self.twitch_refresh_token.clone();
        let (tx, rx) = mpsc::channel();
        self.twitch_token_refresh_rx = Some(rx);
        let _ = thread::Builder::new()
            .name("vantacast-twitch-refresh".to_owned())
            .spawn(move || {
                let _ = tx.send(refresh_twitch_oauth_token(&rt));
            });
    }

    fn drain_twitch_token_refresh(&mut self) {
        let res = if let Some(rx) = &self.twitch_token_refresh_rx {
            rx.try_recv().ok()
        } else {
            None
        };
        if let Some(outcome) = res {
            self.twitch_token_refresh_rx = None;
            if let Ok(grant) = outcome {
                self.apply_twitch_oauth_grant(grant, true);
            }
        }
        // If EventSub ever hits 401/expired token while we have a refresh token, silently renew once
        if !self.twitch_refresh_attempted
            && !self.twitch_refresh_token.trim().is_empty()
            && self.chat_manager.twitch_follow_state() == TwitchFollowAlertState::MissingScope
        {
            self.trigger_twitch_token_refresh();
        }
    }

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
                self.set_capture_notice(format!("Failed to start recording: {err}"), true);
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
                    self.set_capture_notice(format!("Recording finalize error: {err}"), true);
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
                self.set_capture_notice(format!("Clip buffer error: {err}"), true);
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
                    self.set_capture_notice(format!("Clip save failed: {err}"), true);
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
        self.clear_capture_error();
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
                LayerKind::WindowCapture { hwnd, title } => {
                    let first_try = CaptureSession::start_window(hwnd, producer.clone());
                    match first_try {
                        Ok(s) => Ok(s),
                        Err(orig_err) => {
                            // Auto-rebind if the game (e.g. Minecraft) restarted or recreated its HWND
                            let base = title.split(" - ").next().unwrap_or(&title).trim();
                            let rebound = if base.len() >= 3 {
                                let base_low = base.to_ascii_lowercase();
                                list_windows().ok().and_then(|wins| {
                                    wins.into_iter().find(|w| {
                                        w.title.to_ascii_lowercase().contains(&base_low)
                                    })
                                })
                            } else {
                                None
                            };
                            if let Some(found) = rebound {
                                if let Some(scene) = self.scenes.get_mut(self.active_scene)
                                    && let Some(layer) =
                                        scene.layers.iter_mut().find(|l| l.id == layer_id)
                                    && let LayerKind::WindowCapture {
                                        hwnd: ref mut h,
                                        title: ref mut t,
                                    } = layer.kind
                                {
                                    *h = found.hwnd;
                                    *t = found.title.clone();
                                }
                                CaptureSession::start_window(found.hwnd, producer)
                            } else {
                                Err(orig_err)
                            }
                        }
                    }
                }
                _ => continue,
            };

            match res {
                Ok(session) => {
                    self.active_captures
                        .insert(layer_id, ActiveCapture { session, consumer });
                }
                Err(err) => {
                    self.set_capture_notice(err.to_string(), true);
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
                Arc::clone(&self.web_overlay_pending),
            ) {
                Ok(worker) => {
                    self.web_overlay_workers.insert(id, worker);
                    self.web_overlay_status
                        .insert(id, "Loading overlay...".to_owned());
                }
                Err(err) => {
                    self.web_overlay_status.insert(id, err.to_string());
                    self.set_capture_notice(format!("Web extension overlay error: {err}"), true);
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

    /// Returns `true` when tabbed into a game on a live GPU-Direct stream using Primary Display
    /// single-device DXGI Desktop Duplication — so we can completely shut down the redundant
    /// WGC monitor capture session (0 DWM FramePool copies, 0 165 Hz WinRT callbacks, 0 extra D3D11 device!).
    fn can_suspend_display_wgc_in_game(&self) -> bool {
        if !self.effective_gaming_mode() || self.needs_wgpu_output() || !self.is_streaming() {
            return false;
        }
        let all_gpu_direct = [
            self.stream_session_landscape.as_ref(),
            self.stream_session_vertical.as_ref(),
        ]
        .into_iter()
        .flatten()
        .all(|s| s.is_gpu_direct());
        if !all_gpu_direct {
            return false;
        }
        let Some(scene) = self.scenes.get(self.active_scene) else {
            return false;
        };
        let has_display = scene
            .layers
            .iter()
            .any(|l| l.visible && matches!(l.kind, LayerKind::DisplayCapture { .. }));
        let has_window = scene
            .layers
            .iter()
            .any(|l| l.visible && matches!(l.kind, LayerKind::WindowCapture { .. }));
        has_display && !has_window
    }

    fn sync_capture_pause_state(&mut self) {
        let pause_preview = self.effective_gaming_mode() && !self.needs_wgpu_output();

        // While tabbed into Valorant streaming Primary Display via single-device DXGI Desktop Duplication,
        // stop the redundant WGC monitor capture session completely so Windows keeps clean Flip/MPO scanout
        // with ZERO 165 Hz WGC callbacks! Restart it seamlessly the instant you Alt-Tab back to VantaCast.
        if self.can_suspend_display_wgc_in_game() {
            let display_ids: Vec<u64> = self
                .scenes
                .get(self.active_scene)
                .map(|s| {
                    s.layers
                        .iter()
                        .filter(|l| matches!(l.kind, LayerKind::DisplayCapture { .. }))
                        .map(|l| l.id)
                        .collect()
                })
                .unwrap_or_default();
            for id in display_ids {
                if let Some(cap) = self.active_captures.remove(&id) {
                    cap.session.stop();
                }
            }
        } else if self.capturing_enabled && !pause_preview {
            let missing_display = self.scenes.get(self.active_scene).is_some_and(|s| {
                s.layers.iter().any(|l| {
                    l.visible
                        && matches!(l.kind, LayerKind::DisplayCapture { .. })
                        && !self.active_captures.contains_key(&l.id)
                })
            });
            if missing_display {
                self.sync_scene_captures();
                return;
            }
        }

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
        self.web_overlay_pending.store(false, Ordering::Release);
        let mut web_err_toast: Option<String> = None;
        let mut any_frame_updated = false;
        while let Ok(web_frame) = self.web_overlay_rx.try_recv() {
            if let Some(err) = web_frame.error {
                self.web_overlay_status
                    .insert(web_frame.layer_id, err.clone());
                web_err_toast = Some(err);
                continue;
            }
            if web_frame.width == 0 || web_frame.height == 0 || web_frame.rgba.is_empty() {
                continue;
            }
            self.web_overlay_status.remove(&web_frame.layer_id);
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
            self.canvas_dirty = true;
        }
        if any_frame_updated && self.is_streaming() {
            self.sync_gpu_direct_streams();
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
            self.capture_error_is_critical = false;
            self.capture_error_at = Some(Instant::now());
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
        self.spawn_thumbnail_capture(true);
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

    fn thumb_state(&self, key: &ThumbKey) -> (Option<TextureId>, bool) {
        match self.source_thumbs.get(key) {
            Some(Some(handle)) => (Some(handle.id()), false),
            Some(None) => (None, false),
            None => (None, self.thumb_rx.is_some()),
        }
    }

    fn spawn_thumbnail_capture(&mut self, include_monitors: bool) {
        self.source_thumbs.clear();
        let monitor_count = if include_monitors {
            self.monitors.len()
        } else {
            0
        };
        let hwnds: Vec<isize> = self.windows.iter().map(|w| w.hwnd).collect();
        let (tx, rx) = mpsc::channel();
        self.thumb_rx = Some(rx);

        thread::Builder::new()
            .name("rustcast-thumbs".to_owned())
            .spawn(move || {
                for idx in 0..monitor_count {
                    let img = capture_monitor_thumbnail(idx);
                    if tx.send((ThumbKey::Monitor(idx), img)).is_err() {
                        return;
                    }
                }
                for hwnd in hwnds {
                    let img = capture_window_thumbnail(hwnd);
                    if tx.send((ThumbKey::Window(hwnd), img)).is_err() {
                        return;
                    }
                }
            })
            .ok();
    }

    fn drain_thumbnails(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.thumb_rx else { return };
        let mut disconnected = false;
        for _ in 0..8 {
            match rx.try_recv() {
                Ok((key, Some(img))) => {
                    let color_img = ColorImage::from_rgba_unmultiplied(
                        [img.width as usize, img.height as usize],
                        &img.rgba,
                    );
                    let handle = ctx.load_texture(
                        format!("src_thumb_{:?}", key),
                        color_img,
                        TextureOptions::LINEAR,
                    );
                    self.source_thumbs.insert(key, Some(handle));
                }
                Ok((key, None)) => {
                    self.source_thumbs.insert(key, None);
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

        if (canvas_resp.clicked() || canvas_resp.secondary_clicked())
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

        // Right-click context menu directly on canvas layers for natural Z-ordering & actions
        let mut ctx_action: Option<&'static str> = None;
        if let Some(sel_id) = self.selected_layer_id
            && let Some(scene) = self.scenes.get(self.active_scene)
            && let Some((sel_idx, sel_layer)) = scene
                .layers
                .iter()
                .enumerate()
                .find(|(_, l)| l.id == sel_id)
        {
            let layer_name = sel_layer.name.clone();
            let is_top = sel_idx + 1 >= scene.layers.len();
            let is_bottom = sel_idx == 0;
            let is_locked = sel_layer.locked;
            let is_vis = sel_layer.visible_for(target);
            canvas_resp.context_menu(|ui| {
                ui.set_min_width(168.0);
                ui.label(
                    RichText::new(&layer_name)
                        .strong()
                        .size(11.0)
                        .color(theme::MUTED),
                );
                ui.separator();
                if ui
                    .add_enabled(!is_top, egui::Button::new("Bring to Front"))
                    .clicked()
                {
                    ctx_action = Some("front");
                    ui.close();
                }
                if ui
                    .add_enabled(!is_top, egui::Button::new("Move Up"))
                    .clicked()
                {
                    ctx_action = Some("up");
                    ui.close();
                }
                if ui
                    .add_enabled(!is_bottom, egui::Button::new("Move Down"))
                    .clicked()
                {
                    ctx_action = Some("down");
                    ui.close();
                }
                if ui
                    .add_enabled(!is_bottom, egui::Button::new("Send to Back"))
                    .clicked()
                {
                    ctx_action = Some("back");
                    ui.close();
                }
                ui.separator();
                if ui.button("Fit Full Screen").clicked() {
                    ctx_action = Some("fit_full");
                    ui.close();
                }
                if ui
                    .button(if is_locked {
                        "Unlock Source"
                    } else {
                        "Lock Source"
                    })
                    .clicked()
                {
                    ctx_action = Some("lock");
                    ui.close();
                }
                if ui
                    .button(if is_vis { "Hide Source" } else { "Show Source" })
                    .clicked()
                {
                    ctx_action = Some("vis");
                    ui.close();
                }
                ui.separator();
                if ui
                    .button(RichText::new("Remove Source").color(theme::LIVE))
                    .clicked()
                {
                    ctx_action = Some("remove");
                    ui.close();
                }
            });
        }
        if let Some(act) = ctx_action
            && let Some(sel_id) = self.selected_layer_id
        {
            let mut changed = false;
            if let Some(scene) = self.scenes.get_mut(self.active_scene)
                && let Some(idx) = scene.layers.iter().position(|l| l.id == sel_id)
            {
                match act {
                    "front" => changed = scene.move_layer_to_front(idx).is_some(),
                    "up" => changed = scene.move_layer_up(idx).is_some(),
                    "down" => changed = scene.move_layer_down(idx).is_some(),
                    "back" => changed = scene.move_layer_to_back(idx).is_some(),
                    "fit_full" => {
                        *scene.layers[idx].transform_mut_for(target) =
                            if target == CanvasTarget::Landscape {
                                LayerTransform::fullscreen_stretch()
                            } else {
                                LayerTransform::fullscreen()
                            };
                        changed = true;
                    }
                    "lock" => {
                        scene.layers[idx].locked = !scene.layers[idx].locked;
                        changed = true;
                    }
                    "vis" => {
                        let cur = scene.layers[idx].visible_for(target);
                        *scene.layers[idx].visible_mut_for(target) = !cur;
                        changed = true;
                    }
                    "remove" => {
                        self.remove_layer_by_id(sel_id);
                        self.sync_scene_captures();
                        changed = true;
                    }
                    _ => {}
                }
            }
            if changed {
                self.canvas_dirty = true;
                self.sync_gpu_direct_streams();
                let _ = self.save_studio_config();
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

        // Show clear preview-only status inside unrendered WebOverlay boxes (never silent black shadow!)
        if let Some(scene) = self.scenes.get(self.active_scene) {
            let p = ui.painter();
            for layer in &scene.layers {
                if !layer.visible_for(target)
                    || !matches!(layer.kind, LayerKind::WebOverlay { .. })
                    || self.overlay_pixel_cache.contains_key(&layer.id)
                {
                    continue;
                }
                let t = layer.transform_for(target);
                let r = Rect::from_min_size(
                    Pos2::new(
                        canvas_rect.left() + t.x * canvas_rect.width(),
                        canvas_rect.top() + t.y * canvas_rect.height(),
                    ),
                    egui::vec2(t.width * canvas_rect.width(), t.height * canvas_rect.height()),
                );
                let msg = self
                    .web_overlay_status
                    .get(&layer.id)
                    .map(String::as_str)
                    .unwrap_or("Loading overlay...");
                let is_err = msg != "Loading overlay...";
                let short_msg: String = if msg.len() > 54 {
                    format!("{}...", &msg[..51])
                } else {
                    msg.to_owned()
                };
                p.text(
                    r.center(),
                    egui::Align2::CENTER_CENTER,
                    short_msg,
                    egui::FontId::proportional(11.5),
                    if is_err { theme::WARN } else { theme::MUTED },
                );
            }
        }

        // Live preview of the native hardware-VPE On-Stream Alert Banner (exact 1:1 placement & fade)
        if let (Some(tex), Some(spec)) = (
            &self.alert_preview_tex,
            self.alert_queue.active_vpe_spec(dim, false),
        ) {
            let cw = dim[0].max(1) as f32;
            let ch = dim[1].max(1) as f32;
            let d = alert_dest_rect(dim);
            let dst = Rect::from_min_max(
                Pos2::new(
                    canvas_rect.left() + (d.left as f32 / cw) * canvas_rect.width(),
                    canvas_rect.top() + (d.top as f32 / ch) * canvas_rect.height(),
                ),
                Pos2::new(
                    canvas_rect.left() + (d.right as f32 / cw) * canvas_rect.width(),
                    canvas_rect.top() + (d.bottom as f32 / ch) * canvas_rect.height(),
                ),
            );
            let alpha = (spec.opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
            ui.painter().image(
                tex.id(),
                dst,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::from_rgba_unmultiplied(255, 255, 255, alpha),
            );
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

    fn draw_viewport(&mut self, ui: &mut egui::Ui) {
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::VIEWPORT_BG)
                    .inner_margin(egui::Margin::same(12)),
            )
            .show(ui, |ui| {
                // Auto-dismiss non-critical notices (e.g. a closed capture window) after 10s
                if self.capture_error.is_some()
                    && !self.capture_error_is_critical
                    && let Some(at) = self.capture_error_at
                    && at.elapsed() >= Duration::from_secs(10)
                {
                    self.clear_capture_error();
                }

                let mut dismiss_err = false;
                if let Some(err) = &self.capture_error {
                    let (fill_col, border_col, text_col) = if self.capture_error_is_critical {
                        (
                            Color32::from_rgb(45, 16, 20),
                            theme::LIVE,
                            Color32::from_rgb(252, 165, 165),
                        )
                    } else {
                        (
                            Color32::from_rgb(38, 30, 14),
                            theme::WARN,
                            Color32::from_rgb(253, 224, 152),
                        )
                    };
                    egui::Frame::new()
                        .fill(fill_col)
                        .stroke(Stroke::new(1.0, border_col))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(err).size(12.0).color(text_col));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.small_button("Dismiss").clicked() {
                                            dismiss_err = true;
                                        }
                                    },
                                );
                            });
                        });
                    ui.add_space(6.0);
                }
                if dismiss_err {
                    self.clear_capture_error();
                }

                // Clean, non-overlapping transform inspector bar pinned cleanly ABOVE the canvas(es)
                let mut history_action: Option<bool> = None;
                let mut refresh_web_id: Option<u64> = None;
                let mut open_web_window: Option<(String, u32, u32)> = None;
                let mut rerender_text: Option<(u64, String, u32, [u8; 3], bool, bool)> = None;
                let active_target = self.active_canvas;
                if let Some(sel_id) = self.selected_layer_id
                    && let Some(scene) = self.scenes.get_mut(self.active_scene)
                    && let Some(layer) = scene.layers.iter_mut().find(|l| l.id == sel_id)
                {
                    egui::Frame::new()
                        .fill(theme::SURFACE)
                        .stroke(Stroke::new(1.0, theme::LINE))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
                                let short_name: String = if layer.name.chars().count() > 18 {
                                    let mut s: String = layer.name.chars().take(16).collect();
                                    s.push_str("..");
                                    s
                                } else {
                                    layer.name.clone()
                                };
                                ui.label(
                                    RichText::new(format!(
                                        "[{}] {}",
                                        active_target.short_label(),
                                        short_name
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
                                    cur_fit.label(),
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
                                if let LayerKind::TextOverlay {
                                    text,
                                    font_size,
                                    color,
                                    shadow,
                                    background_box,
                                } = &mut layer.kind
                                {
                                    let mut text_changed = false;
                                    ui.separator();
                                    ui.label(RichText::new("Text").size(11.5).color(theme::MUTED));
                                    if ui
                                        .add(
                                            egui::TextEdit::singleline(text)
                                                .hint_text("Write text...")
                                                .desired_width(160.0),
                                        )
                                        .changed()
                                    {
                                        let trimmed = text.trim();
                                        layer.name = if trimmed.is_empty() {
                                            "Text".to_owned()
                                        } else {
                                            let first = trimmed.lines().next().unwrap_or(trimmed);
                                            let preview: String = first.chars().take(24).collect();
                                            format!("Text: {preview}")
                                        };
                                        text_changed = true;
                                    }
                                    ui.label(RichText::new("Size").size(11.5).color(theme::MUTED));
                                    if ui
                                        .add(
                                            egui::DragValue::new(font_size)
                                                .speed(1)
                                                .range(20..=140),
                                        )
                                        .changed()
                                    {
                                        text_changed = true;
                                    }
                                    const TEXT_COLORS: [[u8; 3]; 6] = [
                                        [248, 248, 252],
                                        [16, 16, 20],
                                        [83, 252, 24],
                                        [169, 112, 255],
                                        [255, 69, 58],
                                        [255, 214, 10],
                                    ];
                                    for swatch in TEXT_COLORS {
                                        let active = *color == swatch;
                                        let sw_col =
                                            Color32::from_rgb(swatch[0], swatch[1], swatch[2]);
                                        let (r, resp) = ui.allocate_exact_size(
                                            egui::vec2(14.0, 14.0),
                                            egui::Sense::click(),
                                        );
                                        ui.painter().circle_filled(r.center(), 6.0, sw_col);
                                        ui.painter().circle_stroke(
                                            r.center(),
                                            6.5,
                                            Stroke::new(
                                                if active { 1.8 } else { 1.0 },
                                                if active { theme::ACCENT } else { theme::LINE },
                                            ),
                                        );
                                        if resp.clicked() && !active {
                                            *color = swatch;
                                            text_changed = true;
                                        }
                                    }
                                    if ui.checkbox(shadow, "Shadow").changed() {
                                        text_changed = true;
                                    }
                                    if ui.checkbox(background_box, "Box").changed() {
                                        text_changed = true;
                                    }
                                    if text_changed {
                                        rerender_text = Some((
                                            layer.id,
                                            text.clone(),
                                            *font_size,
                                            *color,
                                            *shadow,
                                            *background_box,
                                        ));
                                        self.canvas_dirty = true;
                                    }
                                }
                            });
                        });
                    ui.add_space(8.0);
                }
                if let Some((tid, txt, fsize, col, sh, bg)) = rerender_text {
                    self.upload_text_layer(tid, &txt, fsize, col, sh, bg);
                    self.sync_gpu_direct_streams();
                    let _ = self.save_studio_config();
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
                            self.set_capture_notice(err.to_string(), true);
                        }
                    }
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
        self.drain_privacy_media_workers(ui.ctx());
        self.drain_alert_sound_workers();
        self.poll_and_composite();
        self.monitor_stream_health();
        self.drain_twitch_sync();
        self.drain_twitch_oauth_flow();
        self.drain_twitch_token_refresh();
        self.drain_twitch_login_resolve();
        self.drain_chat_events();
        self.tick_stream_alerts(ui.ctx());
        if self.chat_hud.sync(
            &mut self.chat_hud_cfg,
            &self.chat_messages,
            &self.chat_message_times,
        ) {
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

        let (upd_toast, upd_relaunch) = self.updater.poll();
        if let Some(msg) = upd_toast {
            self.toast(msg);
        }
        if upd_relaunch {
            let _ = self.save_studio_config();
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            return;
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

            if self.show_add_source_modal || self.show_privacy_popover {
                self.drain_thumbnails(ui.ctx());
            } else if self.thumb_rx.is_some() {
                self.thumb_rx = None;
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
            self.draw_alert_sound_popover(ui.ctx());
            self.draw_go_live_modal(ui.ctx());
            self.draw_add_source_modal(ui.ctx());
            self.draw_settings_modal(ui.ctx());
            self.draw_update_prompt_modal(ui.ctx());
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
                || self.source_drag_id.is_some()
                || self.alert_queue.is_active()
                || self.thumb_rx.is_some()
                || self.twitch_oauth_flow_rx.is_some()
                || self.has_active_animations()
                || self.updater.is_busy()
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
            if let Some(rem) = self.alert_queue.remaining_duration() {
                // Schedule ONE wake right when the active on-stream alert finishes to clear VRAM
                self.bg_zero_hz_sleep.store(false, Ordering::Release);
                ui.ctx()
                    .request_repaint_after(rem.max(Duration::from_millis(250)));
            } else {
                // TRUE 0.00 Hz ZERO-PRESENT SLEEP BEHIND VALORANT (even with Chat HUD & Alerts ON!):
                // Literally ZERO wgpu SwapChain::Present() calls while in-game!
                // Pure-Win32 `rustcast-bg-wake` wakes the UI ONLY when you Alt-Tab back OR when a real
                // viewer chat message / follow / sub / donation arrives!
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
        if let Some(cancel) = self.twitch_oauth_flow_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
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
