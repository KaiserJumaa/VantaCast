//! Main RustCast hybrid desktop UI: OBS bottom docks + collapsible Creator/Chat rail
//! + Gaming Mode (0% UI GPU preview pause) + live Windows Graphics Capture preview.

use crate::icons::{self, IconKind};
use crate::widgets::{self, StudioButtonStyle};
use crate::{layout, theme};
use eframe::egui::{self, Color32, CornerRadius, RichText, Stroke, TextureId};
use eframe::egui_wgpu::{RenderState, wgpu};
use rustcast_audio::{
    AudioDeviceInfo, AudioDeviceKind, AudioMeterStream, linear_to_meter_level, list_devices,
    smooth_meter,
};
use rustcast_capture::{CaptureSession, list_monitors};
use rustcast_core::{CaptureSource, FrameConsumer, LatestFrameMailbox, PipelineMetrics};
use std::time::{Duration, Instant};

struct AudioTrack {
    id: u64,
    label: String,
    kind: AudioDeviceKind,
    /// `None` means Windows System Default for this kind.
    selected_device_id: Option<String>,
    volume: f32,
    muted: bool,
    smoothed_meter: f32,
    stream: Option<AudioMeterStream>,
}

impl AudioTrack {
    fn new(id: u64, label: String, kind: AudioDeviceKind, device_id: Option<String>, volume: f32) -> Self {
        let stream = AudioMeterStream::start(kind, device_id.clone()).ok();
        Self {
            id,
            label,
            kind,
            selected_device_id: device_id,
            volume,
            muted: false,
            smoothed_meter: 0.0,
            stream,
        }
    }

    fn restart_stream(&mut self) {
        if let Some(s) = self.stream.take() {
            s.stop();
        }
        self.smoothed_meter = 0.0;
        self.stream = AudioMeterStream::start(self.kind, self.selected_device_id.clone()).ok();
    }

    fn update_meter(&mut self, dt_secs: f32) {
        let raw_peak = if self.muted {
            0.0
        } else {
            self.stream
                .as_ref()
                .map(AudioMeterStream::peak_linear)
                .unwrap_or(0.0)
                * self.volume
        };
        let target = linear_to_meter_level(raw_peak);
        self.smoothed_meter = smooth_meter(self.smoothed_meter, target, dt_secs);
    }
}

struct GpuPreviewTexture {
    texture: wgpu::Texture,
    texture_id: TextureId,
    size: [u32; 2],
}

struct ChatMessage {
    author: String,
    color: Color32,
    body: String,
}

struct ActivityEvent {
    user: String,
    action: String,
    age: String,
}

pub struct RustCastApp {
    monitors: Vec<CaptureSource>,
    selected_monitor: usize,

    capture_session: Option<CaptureSession>,
    frame_consumer: Option<FrameConsumer>,
    wgpu_state: Option<RenderState>,
    gpu_preview: Option<GpuPreviewTexture>,
    last_frame_size: [u32; 2],
    metrics: PipelineMetrics,
    capture_error: Option<String>,

    // Performance & UI toggles
    gaming_mode: bool,
    show_creator_rail: bool,

    // OBS-style Scenes & Sources state
    scenes: Vec<String>,
    active_scene: usize,
    source_display_enabled: bool,
    source_cam_enabled: bool,
    source_border_enabled: bool,
    source_overlay_enabled: bool,

    // Live WASAPI Audio Mixer state (multiple outputs + multiple microphones)
    output_devices: Vec<AudioDeviceInfo>,
    input_devices: Vec<AudioDeviceInfo>,
    audio_tracks: Vec<AudioTrack>,
    next_track_id: u64,
    last_meter_tick: Instant,
    status_toast: Option<(String, Instant)>,

    // Creator rail (Activity Feed + Live Chat)
    activities: Vec<ActivityEvent>,
    chat_messages: Vec<ChatMessage>,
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

        let output_devices = list_devices(AudioDeviceKind::OutputLoopback).unwrap_or_default();
        let input_devices = list_devices(AudioDeviceKind::InputMic).unwrap_or_default();

        let audio_tracks = vec![
            AudioTrack::new(
                1,
                "Desktop Audio".to_owned(),
                AudioDeviceKind::OutputLoopback,
                None,
                0.85,
            ),
            AudioTrack::new(
                2,
                "Microphone".to_owned(),
                AudioDeviceKind::InputMic,
                None,
                0.90,
            ),
        ];

        Self {
            monitors,
            selected_monitor: 0,
            capture_session: None,
            frame_consumer: None,
            wgpu_state: cc.wgpu_render_state.clone(),
            gpu_preview: None,
            last_frame_size: [1920, 1080],
            metrics: PipelineMetrics::new(60),
            capture_error,
            gaming_mode: false,
            show_creator_rail: true,
            scenes: vec![
                "Main Gameplay".to_owned(),
                "Just Chatting".to_owned(),
                "Starting Soon".to_owned(),
                "Be Right Back".to_owned(),
            ],
            active_scene: 0,
            source_display_enabled: true,
            source_cam_enabled: true,
            source_border_enabled: true,
            source_overlay_enabled: true,
            output_devices,
            input_devices,
            audio_tracks,
            next_track_id: 3,
            last_meter_tick: Instant::now(),
            status_toast: None,
            activities: vec![
                ActivityEvent {
                    user: "System".to_owned(),
                    action: "WGC capture ready".to_owned(),
                    age: "now".to_owned(),
                },
                ActivityEvent {
                    user: "Phase 5".to_owned(),
                    action: "Twitch/YT feed".to_owned(),
                    age: "--".to_owned(),
                },
            ],
            chat_messages: vec![ChatMessage {
                author: "RustCast".to_owned(),
                color: theme::ACCENT,
                body: "Live chat panel ready. Select a monitor and click Start Capture.".to_owned(),
            }],
            chat_draft: String::new(),
            alert_until: None,
        }
    }

    fn is_capturing(&self) -> bool {
        self.capture_session
            .as_ref()
            .map(CaptureSession::is_running)
            .unwrap_or(false)
    }

    fn refresh_monitors(&mut self) {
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
    }

    fn start_capture(&mut self) {
        self.stop_capture();
        if self.monitors.is_empty() {
            self.capture_error = Some("No active monitors detected.".to_owned());
            return;
        }

        let (producer, consumer) = LatestFrameMailbox::new();
        consumer.set_preview_paused(self.gaming_mode);

        match CaptureSession::start_monitor(self.selected_monitor, producer) {
            Ok(session) => {
                self.capture_session = Some(session);
                self.frame_consumer = Some(consumer);
                self.metrics.reset();
                self.capture_error = None;
            }
            Err(err) => {
                self.capture_error = Some(err.to_string());
            }
        }
    }

    fn stop_capture(&mut self) {
        if let Some(session) = self.capture_session.take() {
            session.stop();
        }
        self.frame_consumer = None;
        self.metrics.reset();
    }

    fn set_gaming_mode(&mut self, enabled: bool) {
        self.gaming_mode = enabled;
        if let Some(consumer) = &self.frame_consumer {
            consumer.set_preview_paused(enabled);
        }
    }

    fn poll_latest_frame(&mut self) {
        if self.gaming_mode || !self.source_display_enabled {
            return;
        }

        // Detect if capture stopped unexpectedly (e.g., monitor disconnected).
        if let Some(session) = &self.capture_session
            && !session.is_running()
        {
            self.capture_session = None;
            self.frame_consumer = None;
            self.capture_error =
                Some("Capture session ended (target closed or disconnected).".to_owned());
            return;
        }

        let Some(consumer) = &self.frame_consumer else {
            return;
        };
        let Some(wgpu_state) = &self.wgpu_state else {
            return;
        };

        if let Some(frame) = consumer.take_latest() {
            let latency_ms = frame.captured_at.elapsed().as_secs_f64() * 1000.0;
            self.metrics.record_frame(latency_ms);
            self.last_frame_size = [frame.width, frame.height];

            let needs_realloc = self
                .gpu_preview
                .as_ref()
                .map(|p| p.size != [frame.width, frame.height])
                .unwrap_or(true);

            if needs_realloc {
                let texture = wgpu_state.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("rustcast_live_preview"),
                    size: wgpu::Extent3d {
                        width: frame.width,
                        height: frame.height,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                });
                let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                let mut renderer = wgpu_state.renderer.write();
                let texture_id = match &self.gpu_preview {
                    Some(existing) => {
                        renderer.update_egui_texture_from_wgpu_texture(
                            &wgpu_state.device,
                            &view,
                            wgpu::FilterMode::Linear,
                            existing.texture_id,
                        );
                        existing.texture_id
                    }
                    None => renderer.register_native_texture(
                        &wgpu_state.device,
                        &view,
                        wgpu::FilterMode::Linear,
                    ),
                };
                self.gpu_preview = Some(GpuPreviewTexture {
                    texture,
                    texture_id,
                    size: [frame.width, frame.height],
                });
            }

            if let Some(preview) = &self.gpu_preview {
                wgpu_state.queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &preview.texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    &frame.rgba,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(frame.width * 4),
                        rows_per_image: Some(frame.height),
                    },
                    wgpu::Extent3d {
                        width: frame.width,
                        height: frame.height,
                        depth_or_array_layers: 1,
                    },
                );
            }

            // Recycle the 8 MB pixel buffer right back to the capture thread (zero heap churn).
            consumer.recycle_buffer(frame.rgba);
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
                    // Brand
                    icons::draw(ui, IconKind::Bolt, 16.0, theme::ACCENT);
                    ui.label(RichText::new("RustCast").strong().size(15.0).color(theme::INK));
                    ui.add_space(6.0);

                    // Monitor selector
                    let current_label = self
                        .monitors
                        .get(self.selected_monitor)
                        .map(|m| m.name.as_str())
                        .unwrap_or("No Display");

                    let mut restart_capture = false;
                    let is_capturing = self.is_capturing();
                    egui::ComboBox::from_id_salt("monitor_picker")
                        .width(230.0)
                        .selected_text(current_label)
                        .show_ui(ui, |ui| {
                            for (idx, mon) in self.monitors.iter().enumerate() {
                                if ui
                                    .selectable_value(&mut self.selected_monitor, idx, &mon.name)
                                    .changed()
                                    && is_capturing
                                {
                                    restart_capture = true;
                                }
                            }
                        });
                    if restart_capture {
                        self.start_capture();
                    }

                    if ui.button("Refresh").clicked() {
                        self.refresh_monitors();
                        self.output_devices =
                            list_devices(AudioDeviceKind::OutputLoopback).unwrap_or_default();
                        self.input_devices =
                            list_devices(AudioDeviceKind::InputMic).unwrap_or_default();
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // Creator Rail toggle with vector icon
                        if widgets::top_pill_button(
                            ui,
                            IconKind::Sidebar,
                            "Creator Rail",
                            self.show_creator_rail.then_some(theme::ACCENT),
                        )
                        .clicked()
                        {
                            self.show_creator_rail = !self.show_creator_rail;
                        }

                        // Gaming Mode toggle (0% UI GPU steal) with vector eye icon
                        let gm_label = if self.gaming_mode {
                            "Gaming Mode: On"
                        } else {
                            "Gaming Mode: Off"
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
                        .on_hover_text("Pause UI preview rendering for 0% GPU impact while gaming")
                        .clicked()
                        {
                            self.set_gaming_mode(!self.gaming_mode);
                        }

                        // Telemetry strip (tabular monospace)
                        let dropped = self
                            .frame_consumer
                            .as_ref()
                            .map(FrameConsumer::dropped_count)
                            .unwrap_or(0);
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
                    let dot_color = if self.is_capturing() {
                        theme::OK
                    } else {
                        theme::MUTED
                    };
                    icons::status_dot(ui, 3.5, dot_color);
                    let status = if self.is_capturing() && self.gaming_mode {
                        "CAPTURE ACTIVE · GAMING MODE (PREVIEW PAUSED)"
                    } else if self.is_capturing() {
                        "CAPTURE ACTIVE · WGC RGBA8"
                    } else {
                        "IDLE · ZERO BACKGROUND LOAD"
                    };
                    ui.label(RichText::new(status).monospace().size(11.5).color(theme::MUTED));

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!(
                                "Canvas {}x{} · Native Rust wgpu",
                                self.last_frame_size[0], self.last_frame_size[1]
                            ))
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
            .default_size(270.0)
            .size_range(220.0..=380.0)
            .frame(
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .stroke(Stroke::new(1.0, theme::LINE))
                    .inner_margin(egui::Margin::same(10)),
            )
            .show(ui, |ui| {
                // Activity Feed section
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
                            self.activities.insert(
                                0,
                                ActivityEvent {
                                    user: "TestViewer".to_owned(),
                                    action: "triggered alert".to_owned(),
                                    age: "now".to_owned(),
                                },
                            );
                        }
                    });
                });
                ui.separator();

                for ev in self.activities.iter().take(4) {
                    egui::Frame::new()
                        .fill(theme::ELEVATED)
                        .corner_radius(CornerRadius::same(5))
                        .inner_margin(egui::Margin::symmetric(8, 5))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(&ev.user).strong().size(12.0).color(theme::ACCENT));
                                ui.label(RichText::new(&ev.action).size(12.0).color(theme::INK));
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    ui.label(
                                        RichText::new(&ev.age)
                                            .monospace()
                                            .size(11.0)
                                            .color(theme::MUTED),
                                    );
                                });
                            });
                        });
                }

                ui.add_space(10.0);

                // Live Chat section
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("LIVE CHAT")
                            .strong()
                            .size(11.5)
                            .color(theme::MUTED),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new("Local Preview")
                                .monospace()
                                .size(11.0)
                                .color(theme::OK),
                        );
                    });
                });
                ui.separator();

                let input_height = 36.0;
                let scroll_height = (ui.available_height() - input_height - 20.0).max(120.0);

                egui::Frame::new()
                    .fill(theme::BG_DEEP)
                    .stroke(Stroke::new(1.0, theme::LINE))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_min_size(egui::vec2(ui.available_width(), scroll_height));
                        egui::ScrollArea::vertical()
                            .min_scrolled_height(scroll_height)
                            .max_height(scroll_height)
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                for msg in &self.chat_messages {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing.x = 5.0;
                                        ui.label(
                                            RichText::new(&msg.author)
                                                .strong()
                                                .size(12.0)
                                                .color(msg.color),
                                        );
                                        ui.label(RichText::new(&msg.body).size(12.0).color(theme::INK));
                                    });
                                    ui.add_space(3.0);
                                }
                            });
                    });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.chat_draft)
                            .hint_text("Send message...")
                            .desired_width((ui.available_width() - 62.0).max(60.0)),
                    );
                    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if (ui.button("Send").clicked() || enter) && !self.chat_draft.trim().is_empty()
                    {
                        let body = self.chat_draft.trim().to_owned();
                        self.chat_messages.push(ChatMessage {
                            author: "You".to_owned(),
                            color: theme::OK,
                            body,
                        });
                        self.chat_draft.clear();
                    }
                });
            });
    }

    fn draw_obs_bottom_docks(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("obs_docks")
            .resizable(true)
            .default_size(242.0)
            .size_range(205.0..=340.0)
            .frame(
                egui::Frame::new()
                    .fill(theme::BG_DEEP)
                    .stroke(Stroke::new(1.0, theme::LINE))
                    .inner_margin(egui::Margin::same(8)),
            )
            .show(ui, |ui| {
                let avail_w = ui.available_width();
                let avail_h = ui.available_height();
                let gap = 8.0;
                let [w_scenes, w_sources, w_audio, w_controls] =
                    layout::compute_dock_widths(avail_w, gap);

                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;

                    // Dock 1: Scenes (OBS style)
                    ui.allocate_ui_with_layout(
                        egui::vec2(w_scenes, avail_h),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            theme::dock_frame().show(ui, |ui| {
                                let inner_w = (w_scenes - 22.0).max(80.0);
                                let inner_h = (avail_h - 22.0).max(120.0);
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
                                            }
                                            if widgets::icon_button(ui, IconKind::Plus, "Add Scene")
                                                .clicked()
                                            {
                                                let n = self.scenes.len() + 1;
                                                self.scenes.push(format!("Scene {}", n));
                                            }
                                        },
                                    );
                                });
                                ui.separator();
                                ui.spacing_mut().item_spacing.y = 4.0;
                                for idx in 0..self.scenes.len() {
                                    let hotkey = format!("F{}", idx + 1);
                                    let selected = idx == self.active_scene;
                                    if widgets::scene_row(ui, &self.scenes[idx], &hotkey, selected)
                                        .clicked()
                                    {
                                        self.active_scene = idx;
                                    }
                                }
                            });
                        },
                    );

                    // Dock 2: Sources (OBS style)
                    ui.allocate_ui_with_layout(
                        egui::vec2(w_sources, avail_h),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            theme::dock_frame().show(ui, |ui| {
                                let inner_w = (w_sources - 22.0).max(80.0);
                                let inner_h = (avail_h - 22.0).max(120.0);
                                ui.set_min_size(egui::vec2(inner_w, inner_h));
                                ui.set_max_width(inner_w);

                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("SOURCES")
                                            .strong()
                                            .size(11.0)
                                            .color(theme::MUTED),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if widgets::icon_button(
                                                ui,
                                                IconKind::Gear,
                                                "Source Properties",
                                            )
                                            .clicked()
                                            {
                                                self.status_toast = Some((
                                                    "Source compositor properties coming in Phase 2"
                                                        .to_owned(),
                                                    Instant::now() + Duration::from_secs(2),
                                                ));
                                            }
                                            if widgets::icon_button(
                                                ui,
                                                IconKind::Plus,
                                                "Add Source",
                                            )
                                            .clicked()
                                            {
                                                self.status_toast = Some((
                                                    "Multi-layer sources coming in Phase 2"
                                                        .to_owned(),
                                                    Instant::now() + Duration::from_secs(2),
                                                ));
                                            }
                                        },
                                    );
                                });
                                ui.separator();
                                ui.spacing_mut().item_spacing.y = 4.0;
                                widgets::source_row(
                                    ui,
                                    IconKind::Monitor,
                                    "Game / Display",
                                    &mut self.source_display_enabled,
                                );
                                widgets::source_row(
                                    ui,
                                    IconKind::Camera,
                                    "Facecam 1080p",
                                    &mut self.source_cam_enabled,
                                );
                                widgets::source_row(
                                    ui,
                                    IconKind::Image,
                                    "Overlay Border",
                                    &mut self.source_border_enabled,
                                );
                                widgets::source_row(
                                    ui,
                                    IconKind::Bolt,
                                    "Native Alerts",
                                    &mut self.source_overlay_enabled,
                                );
                            });
                        },
                    );

                    // Dock 3: Live WASAPI Audio Mixer (multiple outputs + multiple microphones)
                    ui.allocate_ui_with_layout(
                        egui::vec2(w_audio, avail_h),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            theme::dock_frame().show(ui, |ui| {
                                let inner_w = (w_audio - 22.0).max(80.0);
                                let inner_h = (avail_h - 22.0).max(120.0);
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
                                                .on_hover_text("Add another desktop/output audio track")
                                                .clicked()
                                            {
                                                let count = self
                                                    .audio_tracks
                                                    .iter()
                                                    .filter(|t| t.kind == AudioDeviceKind::OutputLoopback)
                                                    .count()
                                                    + 1;
                                                let id = self.next_track_id;
                                                self.next_track_id += 1;
                                                self.audio_tracks.push(AudioTrack::new(
                                                    id,
                                                    format!("Audio Output {}", count),
                                                    AudioDeviceKind::OutputLoopback,
                                                    None,
                                                    0.85,
                                                ));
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
                                                self.audio_tracks.push(AudioTrack::new(
                                                    id,
                                                    format!("Microphone {}", count),
                                                    AudioDeviceKind::InputMic,
                                                    None,
                                                    0.90,
                                                ));
                                            }
                                        },
                                    );
                                });
                                ui.separator();

                                let mut remove_idx: Option<usize> = None;
                                let scroll_h = (inner_h - 30.0).max(90.0);
                                egui::ScrollArea::vertical()
                                    .id_salt("audio_mixer_scroll")
                                    .max_height(scroll_h)
                                    .show(ui, |ui| {
                                        ui.spacing_mut().item_spacing.y = 4.0;
                                        let can_remove_any = self.audio_tracks.len() > 1;

                                        for (idx, track) in self.audio_tracks.iter_mut().enumerate()
                                        {
                                            let icon = match track.kind {
                                                AudioDeviceKind::OutputLoopback => IconKind::Speaker,
                                                AudioDeviceKind::InputMic => IconKind::Mic,
                                            };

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

                                            // Compact device picker right under the slider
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
                                                    .unwrap_or_else(|| "Selected Device".to_owned()),
                                            };

                                            let mut changed = false;
                                            egui::ComboBox::from_id_salt(("audio_dev", track.id))
                                                .width((ui.available_width() - 2.0).max(100.0))
                                                .selected_text(
                                                    RichText::new(selected_label)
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
                                            if changed {
                                                track.restart_stream();
                                            }
                                            ui.add_space(4.0);
                                        }
                                    });

                                if let Some(idx) = remove_idx {
                                    self.audio_tracks.remove(idx);
                                }
                            });
                        },
                    );

                    // Dock 4: Controls (OBS style)
                    ui.allocate_ui_with_layout(
                        egui::vec2(w_controls, avail_h),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            theme::dock_frame().show(ui, |ui| {
                                let inner_w = (w_controls - 22.0).max(80.0);
                                let inner_h = (avail_h - 22.0).max(120.0);
                                ui.set_min_size(egui::vec2(inner_w, inner_h));
                                ui.set_max_width(inner_w);

                                ui.label(
                                    RichText::new("CONTROLS")
                                        .strong()
                                        .size(11.0)
                                        .color(theme::MUTED),
                                );
                                ui.separator();
                                ui.spacing_mut().item_spacing.y = 5.0;

                                let capturing = self.is_capturing();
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
                                        StudioButtonStyle::Primary
                                    },
                                    28.0,
                                )
                                .clicked()
                                {
                                    if capturing {
                                        self.stop_capture();
                                    } else {
                                        self.start_capture();
                                    }
                                }

                                if widgets::studio_button(
                                    ui,
                                    "Start Recording",
                                    None,
                                    StudioButtonStyle::Subtle,
                                    26.0,
                                )
                                .clicked()
                                {
                                    self.status_toast = Some((
                                        "Hardware NVENC/AMF/QSV recording comes in Phase 4"
                                            .to_owned(),
                                        Instant::now() + Duration::from_secs(2),
                                    ));
                                }

                                if widgets::studio_button(
                                    ui,
                                    "Save 30s Replay",
                                    None,
                                    StudioButtonStyle::Subtle,
                                    26.0,
                                )
                                .clicked()
                                {
                                    self.status_toast = Some((
                                        "Instant Replay Buffer comes in Phase 4".to_owned(),
                                        Instant::now() + Duration::from_secs(2),
                                    ));
                                }

                                if widgets::studio_button(
                                    ui,
                                    "Settings",
                                    Some(IconKind::Gear),
                                    StudioButtonStyle::Subtle,
                                    26.0,
                                )
                                .clicked()
                                {
                                    self.status_toast = Some((
                                        "Encoder & RTMP settings panel comes in Phase 4-5"
                                            .to_owned(),
                                        Instant::now() + Duration::from_secs(2),
                                    ));
                                }
                            });
                        },
                    );
                });
            });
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
                    ui.add_space(8.0);
                }

                let avail = ui.available_size();

                if self.gaming_mode {
                    ui.centered_and_justified(|ui| {
                        ui.vertical_centered(|ui| {
                            ui.add_space((avail.y * 0.34).max(0.0));
                            ui.label(
                                RichText::new("GAMING MODE ACTIVE — PREVIEW PAUSED")
                                    .strong()
                                    .size(14.0)
                                    .color(theme::OK),
                            );
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(
                                    "Preview uploads and UI repaints are halted (0% UI GPU usage).\nDisable Gaming Mode in the top bar anytime to view the canvas.",
                                )
                                .size(12.5)
                                .color(theme::MUTED),
                            );
                        });
                    });
                    return;
                }

                if self.is_capturing() && self.source_display_enabled {
                    if let Some(preview) = &self.gpu_preview {
                        let fitted = layout::fit_rect_preserving_aspect(
                            [avail.x, avail.y],
                            self.last_frame_size,
                        );
                        ui.centered_and_justified(|ui| {
                            ui.image((preview.texture_id, egui::vec2(fitted[0], fitted[1])));
                        });
                    } else {
                        ui.centered_and_justified(|ui| {
                            ui.label(
                                RichText::new("Waiting for first frame from Windows Graphics Capture...")
                                    .color(theme::MUTED),
                            );
                        });
                    }
                } else {
                    ui.centered_and_justified(|ui| {
                        ui.vertical_centered(|ui| {
                            ui.add_space((avail.y * 0.36).max(0.0));
                            let scene_name = self
                                .scenes
                                .get(self.active_scene)
                                .map(String::as_str)
                                .unwrap_or("Main Gameplay");
                            ui.label(
                                RichText::new(format!("SCENE: {}", scene_name))
                                    .monospace()
                                    .size(12.0)
                                    .color(theme::ACCENT),
                            );
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new("Preview Idle — Click Start Capture to begin live display preview")
                                    .size(13.5)
                                    .color(theme::MUTED),
                            );
                        });
                    });
                }

                // Native test alert overlay (Phase 6 wires real Twitch/YouTube events)
                if self.source_overlay_enabled
                    && let Some(until) = self.alert_until
                {
                    if Instant::now() < until {
                        let rect = ui.max_rect();
                        let banner_pos = egui::pos2(rect.center().x - 125.0, rect.top() + 14.0);
                        let banner_rect = egui::Rect::from_min_size(banner_pos, egui::vec2(250.0, 32.0));
                        ui.painter().rect_filled(banner_rect, 6.0, Color32::from_rgba_unmultiplied(10, 14, 20, 235));
                        ui.painter().rect_stroke(
                            banner_rect,
                            6.0,
                            Stroke::new(1.0, theme::ACCENT),
                            egui::StrokeKind::Inside,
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

                // Temporary bottom toast for upcoming-phase buttons
                if let Some((msg, until)) = &self.status_toast {
                    if Instant::now() < *until {
                        let rect = ui.max_rect();
                        let toast_rect = egui::Rect::from_center_size(
                            egui::pos2(rect.center().x, rect.bottom() - 24.0),
                            egui::vec2(340.0, 28.0),
                        );
                        ui.painter().rect_filled(
                            toast_rect,
                            5.0,
                            Color32::from_rgba_unmultiplied(16, 19, 25, 240),
                        );
                        ui.painter().rect_stroke(
                            toast_rect,
                            5.0,
                            Stroke::new(1.0, theme::LINE),
                            egui::StrokeKind::Inside,
                        );
                        ui.painter().text(
                            toast_rect.center(),
                            egui::Align2::CENTER_CENTER,
                            msg,
                            egui::FontId::proportional(12.0),
                            theme::INK,
                        );
                    } else {
                        self.status_toast = None;
                    }
                }
            });
    }
}

impl eframe::App for RustCastApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll_latest_frame();

        let now = Instant::now();
        let dt_secs = now.saturating_duration_since(self.last_meter_tick).as_secs_f32();
        self.last_meter_tick = now;
        if !self.gaming_mode {
            for track in &mut self.audio_tracks {
                track.update_meter(dt_secs);
            }
        }

        self.draw_top_bar(ui);
        self.draw_status_bar(ui);
        self.draw_creator_rail(ui);
        self.draw_obs_bottom_docks(ui);
        self.draw_viewport(ui);

        // Zero-input-delay rule: Gaming Mode halts ALL UI repaints (0% GPU/CPU).
        // When Gaming Mode is off, repaint at full speed during live preview,
        // or at a gentle 30 Hz so live WASAPI audio meters stay responsive.
        if !self.gaming_mode {
            if (self.is_capturing() && self.source_display_enabled)
                || self.alert_until.is_some()
                || self.status_toast.is_some()
            {
                ui.ctx().request_repaint();
            } else {
                ui.ctx().request_repaint_after(Duration::from_millis(33));
            }
        }
    }
}

impl Drop for RustCastApp {
    fn drop(&mut self) {
        self.stop_capture();
        self.audio_tracks.clear();
    }
}
