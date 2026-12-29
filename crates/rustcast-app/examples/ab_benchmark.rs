//! Controlled A/B/C hardware benchmark on the user's real GPU/CPU:
//!
//! Compares a real 3D wgpu 1920x1080 high-FPS game workload (~300-450 FPS, plus a 1000 Hz
//! input-scheduling jitter probe) across 3 identical 8-second runs:
//!   1) STREAM OFF (Baseline)
//!   2) VantaCast Zero-Copy GPU-Direct ON (WGC DXGI Shared -> NVIDIA VPE + Overlay -> NVENC + WASAPI AAC)
//!   3) Legacy CPU-Staging Pipeline ON (WGC CPU Readback -> BGRA->RGBA -> CPU NV12 -> H.264 MFT + AAC)

use eframe::egui_wgpu::wgpu;
use rustcast_audio::{AudioDeviceKind, AudioMixer};
use rustcast_capture::CaptureSession;
use rustcast_core::{
    CanvasTarget, LatestFrameMailbox, LayerTransform, MasterClock,
};
use rustcast_encode::{GpuOverlaySpec, GpuOverlayUpload, GpuVideoRect, Mp4EncoderConfig};
use rustcast_output::{
    GpuDirectSceneState, MultiStreamSession, PRIVATE_TEST_INGEST_URL, StreamPlatform, StreamTarget,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

const BENCH_WGSL: &str = r#"
struct Uniforms {
    time: f32,
    _pad0: f32,
    _pad1: f32,
    _pad2: f32,
};
@group(0) @binding(0) var<uniform> u: Uniforms;

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> @builtin(position) vec4<f32> {
    var pos = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -3.0),
        vec2<f32>(-1.0,  1.0),
        vec2<f32>( 3.0,  1.0),
    );
    return vec4<f32>(pos[idx], 0.0, 1.0);
}

@fragment
fn fs_main(@builtin(position) frag: vec4<f32>) -> @location(0) vec4<f32> {
    let uv = frag.xy / vec2<f32>(1920.0, 1080.0);
    var acc = vec3<f32>(0.0);
    var p = uv * 6.0;
    for (var i: i32 = 0; i < 120; i = i + 1) {
        let fi = f32(i) * 0.37 + u.time;
        p = vec2<f32>(
            sin(p.y * 1.3 + fi) + cos(p.x * 1.1 - fi * 0.7),
            cos(p.x * 1.4 - fi) - sin(p.y * 1.2 + fi * 0.5),
        );
        acc = acc + abs(vec3<f32>(p.x, p.y, p.x * p.y)) * 0.01;
    }
    return vec4<f32>(clamp(acc, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
}
"#;

struct BenchStats {
    label: &'static str,
    frames: usize,
    avg_fps: f64,
    one_pct_low_fps: f64,
    point_one_pct_low_fps: f64,
    avg_ft_ms: f64,
    p99_ft_ms: f64,
    input_p999_jitter_ms: f64,
    input_max_jitter_ms: f64,
    cpu_pct: f64,
    ram_mb: f64,
    stream_info: String,
}

fn process_cpu_time_secs() -> f64 {
    unsafe {
        let mut create = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        if GetProcessTimes(
            GetCurrentProcess(),
            &mut create,
            &mut exit,
            &mut kernel,
            &mut user,
        )
        .is_ok()
        {
            let k = ((kernel.dwHighDateTime as u64) << 32) | (kernel.dwLowDateTime as u64);
            let u = ((user.dwHighDateTime as u64) << 32) | (user.dwLowDateTime as u64);
            return (k + u) as f64 / 10_000_000.0;
        }
    }
    0.0
}

fn process_ram_mb() -> f64 {
    unsafe {
        let mut c = PROCESS_MEMORY_COUNTERS {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            ..Default::default()
        };
        if GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut c,
            std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        )
        .is_ok()
        {
            return c.WorkingSetSize as f64 / (1024.0 * 1024.0);
        }
    }
    0.0
}

struct GpuGameHarness {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    bind_group: wgpu::BindGroup,
    uniform_buf: wgpu::Buffer,
    target_view: wgpu::TextureView,
    adapter_name: String,
}

fn block_on_ready<F: std::future::Future>(fut: F) -> F::Output {
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};
    let mut fut = pin!(fut);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(val) => return val,
            Poll::Pending => thread::yield_now(),
        }
    }
}

impl GpuGameHarness {
    fn new() -> Self {
        let instance = wgpu::Instance::default();
        let adapter = block_on_ready(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: None,
            force_fallback_adapter: false,
            ..Default::default()
        }))
        .expect("GPU adapter");
        let adapter_name = adapter.get_info().name.clone();
        let (device, queue) = block_on_ready(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("ab_bench_game"),
            ..Default::default()
        }))
        .expect("GPU device");

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("game_3d_sim"),
            source: wgpu::ShaderSource::Wgsl(BENCH_WGSL.into()),
        });
        let uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("u"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("bg"),
            layout: &bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buf.as_entire_binding(),
            }],
        });
        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("pl"),
            bind_group_layouts: &[Some(&bgl)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("game_pipe"),
            layout: Some(&pl),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("game_rt_1080p"),
            size: wgpu::Extent3d {
                width: 1920,
                height: 1080,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let target_view = tex.create_view(&wgpu::TextureViewDescriptor::default());

        Self {
            device,
            queue,
            pipeline,
            bind_group,
            uniform_buf,
            target_view,
            adapter_name,
        }
    }

    fn render_one_frame(&self, t: f32, passes: u32, cpu_work_us: u64) {
        let mut bytes = [0u8; 16];
        bytes[0..4].copy_from_slice(&t.to_ne_bytes());
        self.queue.write_buffer(&self.uniform_buf, 0, &bytes);
        let mut enc = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.target_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bind_group, &[]);
            for _ in 0..passes {
                pass.draw(0..3, 0..1);
            }
        }
        let sub_idx = self.queue.submit(std::iter::once(enc.finish()));
        if cpu_work_us > 0 {
            // Deterministic CPU game-tick simulation (physics/animation/network tick)
            let c0 = Instant::now();
            let mut acc = 1.0001f64;
            while c0.elapsed().as_micros() < cpu_work_us as u128 {
                for _ in 0..64 {
                    acc = (acc * 1.0000001 + 0.0000003).sin().abs() + 1.0;
                }
            }
            std::hint::black_box(acc);
        }
        let _ = self
            .device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(sub_idx),
                timeout: None,
            });
    }

    fn measure(
        &self,
        label: &'static str,
        passes: u32,
        cpu_work_us: u64,
        warmup: Duration,
        duration: Duration,
        stream_info_fn: impl FnOnce() -> String,
    ) -> BenchStats {
        let stop_input = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_input);
        let input_probe = thread::spawn(move || {
            let mut jitters_us: Vec<u64> = Vec::with_capacity(12_000);
            let target = Duration::from_micros(1000);
            let mut prev = Instant::now();
            while !stop_bg.load(Ordering::Acquire) {
                thread::sleep(Duration::from_micros(500));
                let now = Instant::now();
                let dt = now.saturating_duration_since(prev);
                if dt >= target {
                    jitters_us.push((dt - target).as_micros() as u64);
                    prev = now;
                }
            }
            jitters_us
        });

        let w0 = Instant::now();
        let mut frame_i = 0u64;
        while w0.elapsed() < warmup {
            self.render_one_frame(frame_i as f32 * 0.016, passes, cpu_work_us);
            frame_i += 1;
        }

        let logical_cores = thread::available_parallelism()
            .map(|n| n.get() as f64)
            .unwrap_or(12.0);
        let cpu_start = process_cpu_time_secs();
        let t_start = Instant::now();
        let mut ft_us: Vec<u64> = Vec::with_capacity(8192);
        while t_start.elapsed() < duration {
            let f0 = Instant::now();
            self.render_one_frame(frame_i as f32 * 0.016, passes, cpu_work_us);
            ft_us.push(f0.elapsed().as_micros().max(1) as u64);
            frame_i += 1;
        }
        let wall_secs = t_start.elapsed().as_secs_f64();
        let cpu_secs = (process_cpu_time_secs() - cpu_start).max(0.0);
        let cpu_pct = (cpu_secs / (wall_secs * logical_cores)) * 100.0;
        let ram_mb = process_ram_mb();
        let stream_info = stream_info_fn();

        stop_input.store(true, Ordering::Release);
        let mut jitters = input_probe.join().unwrap_or_default();
        jitters.sort_unstable();
        let input_p999_jitter_ms = if jitters.is_empty() {
            0.0
        } else {
            jitters[((jitters.len() - 1) * 999) / 1000] as f64 / 1000.0
        };
        let input_max_jitter_ms = jitters.last().copied().unwrap_or(0) as f64 / 1000.0;

        let frames = ft_us.len().max(1);
        let total_us: u64 = ft_us.iter().sum();
        let avg_ft_ms = (total_us as f64 / frames as f64) / 1000.0;
        let avg_fps = 1000.0 / avg_ft_ms.max(0.001);

        ft_us.sort_unstable();
        let p99_ft_ms = ft_us[((frames - 1) * 99) / 100] as f64 / 1000.0;

        // 1% low = average FPS of the slowest 1% frames
        let n_1pct = (frames / 100).max(1);
        let slow_1_avg_ms =
            (ft_us[frames - n_1pct..].iter().sum::<u64>() as f64 / n_1pct as f64) / 1000.0;
        let one_pct_low_fps = 1000.0 / slow_1_avg_ms.max(0.001);

        // 0.1% low = average FPS of the slowest 0.1% frames
        let n_01pct = (frames / 1000).max(1);
        let slow_01_avg_ms =
            (ft_us[frames - n_01pct..].iter().sum::<u64>() as f64 / n_01pct as f64) / 1000.0;
        let point_one_pct_low_fps = 1000.0 / slow_01_avg_ms.max(0.001);

        BenchStats {
            label,
            frames,
            avg_fps,
            one_pct_low_fps,
            point_one_pct_low_fps,
            avg_ft_ms,
            p99_ft_ms,
            input_p999_jitter_ms,
            input_max_jitter_ms,
            cpu_pct,
            ram_mb,
            stream_info,
        }
    }
}

fn make_test_target() -> StreamTarget {
    StreamTarget {
        id: 999_999,
        platform: StreamPlatform::Custom,
        name: "Private Test".to_owned(),
        ingest_url: PRIVATE_TEST_INGEST_URL.to_owned(),
        stream_key: "private-benchmark".to_owned(),
        enabled: true,
        canvas: CanvasTarget::Landscape,
    }
}

fn run_suite(harness: &GpuGameHarness, title: &str, passes: u32, cpu_work_us: u64) {
    println!();
    println!("==========================================================================");
    println!("{title}");
    println!("==========================================================================");

    let warmup = Duration::from_secs(2);
    let run_dur = Duration::from_secs(6);

    // 1. BASELINE: STREAM OFF
    let off = harness.measure("1. STREAM OFF (Baseline)", passes, cpu_work_us, warmup, run_dur, || {
        "Stream disabled".to_owned()
    });
    thread::sleep(Duration::from_millis(400));

    // 2. VANTACAST ZERO-COPY GPU-DIRECT ON (1080p60 @ 8 Mbps + WGC + VPE Overlay + WASAPI AAC)
    let clock = MasterClock::new();
    let mixer = AudioMixer::start(clock).ok();
    let (sink_id, audio_rx) = match &mixer {
        Some(m) => {
            m.add_track(1, AudioDeviceKind::OutputLoopback, None, 1.0, false);
            let (id, rx) = m.attach_sink();
            (Some(id), Some(rx))
        }
        None => (None, None),
    };
    let (producer, consumer) = LatestFrameMailbox::new();
    consumer.set_preview_paused(true); // Tabbed into Valorant -> 0 MB/s CPU staging!
    consumer.set_min_interval_ms(15);
    let cap = CaptureSession::start_monitor(0, producer).expect("monitor 0 capture");

    let mut cfg = Mp4EncoderConfig::high_quality(1920, 1080, 60);
    cfg.video_bitrate_bps = 8_000_000;
    let overlay_upload = GpuOverlayUpload {
        layer_id: 42,
        width: 520,
        height: 160,
        rgba: vec![220u8; 520 * 160 * 4],
    };
    let scene = GpuDirectSceneState {
        primary_capture: Some(consumer.clone()),
        dxgi_monitor_index: Some(0),
        privacy_shield_enabled: false,
        privacy_shield_allowed: Vec::new(),
        primary_transform: LayerTransform::fullscreen_stretch(),
        overlays: vec![GpuOverlaySpec {
            layer_id: 42,
            dest: GpuVideoRect {
                left: 1360,
                top: 360,
                right: 1880,
                bottom: 520,
            },
            opacity: 1.0,
        }],
    };
    let gpu_sess = MultiStreamSession::start_gpu_direct(
        vec![make_test_target()],
        cfg,
        audio_rx,
        0,
        clock,
        scene,
        vec![overlay_upload],
    )
    .expect("GPU-Direct stream start");

    let gpu_on = harness.measure("2. GPU-DIRECT ON (Zero-Copy)", passes, cpu_work_us, warmup, run_dur, || {
        let st = gpu_sess.stats();
        let cpu_staged = if consumer.take_latest().is_some() { 1 } else { 0 };
        let t = st.targets.first();
        format!(
            "{} | enc_frames={} drop={} kbps={:.0} cpu_staging_copies={}",
            st.encoder_name,
            st.encoded_video_frames,
            st.dropped_encoder_frames,
            t.map(|x| x.bitrate_kbps).unwrap_or(0.0),
            cpu_staged
        )
    });
    gpu_sess.stop();
    cap.stop();
    if let (Some(id), Some(m)) = (sink_id, &mixer) {
        m.detach_sink(id);
    }
    drop(mixer);
    thread::sleep(Duration::from_millis(500));

    // 3. LEGACY CPU STAGING + CPU NV12 + MFT ON (Old Pipeline — forced 1920x1080 real encode)
    let clock2 = MasterClock::new();
    let mixer2 = AudioMixer::start(clock2).ok();
    let (sink_id2, audio_rx2) = match &mixer2 {
        Some(m) => {
            m.add_track(1, AudioDeviceKind::OutputLoopback, None, 1.0, false);
            let (id, rx) = m.attach_sink();
            (Some(id), Some(rx))
        }
        None => (None, None),
    };
    let (producer2, consumer2) = LatestFrameMailbox::new();
    consumer2.set_preview_paused(false); // Old pipeline requires 8.3 MB/f CPU staging
    consumer2.set_min_interval_ms(15);
    let cap2 = CaptureSession::start_monitor(0, producer2).expect("monitor 0 capture legacy");
    let legacy_sess =
        MultiStreamSession::start(vec![make_test_target()], cfg, audio_rx2, 0)
            .expect("legacy stream start");
    let stop_feed = Arc::new(AtomicBool::new(false));
    let stop_feed_bg = Arc::clone(&stop_feed);
    let cons_bg = consumer2.clone();
    let feeder = thread::spawn(move || {
        let mut rgba_1080p: Vec<u8> = vec![96u8; 1920 * 1080 * 4];
        let frame_iv = Duration::from_micros(16_667);
        let mut next_tick = Instant::now();
        while !stop_feed_bg.load(Ordering::Acquire) {
            if let Some(frame) = cons_bg.take_latest() {
                let copy_len = frame.rgba.len().min(rgba_1080p.len());
                rgba_1080p[..copy_len].copy_from_slice(&frame.rgba[..copy_len]);
                cons_bg.recycle_buffer(frame.rgba);
            }
            if Instant::now() >= next_tick {
                next_tick += frame_iv;
                let pts = clock2.now_pts_us();
                legacy_sess.try_submit_video_frame(1920, 1080, pts, &rgba_1080p);
            } else {
                thread::sleep(Duration::from_millis(1));
            }
        }
        let st = legacy_sess.stats();
        legacy_sess.stop();
        st
    });

    let mut legacy_on = harness.measure("3. LEGACY CPU-COPY ON", passes, cpu_work_us, warmup, run_dur, String::new);
    stop_feed.store(true, Ordering::Release);
    if let Ok(st) = feeder.join() {
        let t = st.targets.first();
        legacy_on.stream_info = format!(
            "{} | enc_frames={} drop={} kbps={:.0}",
            st.encoder_name,
            st.encoded_video_frames,
            st.dropped_encoder_frames,
            t.map(|x| x.bitrate_kbps).unwrap_or(0.0),
        );
    }
    cap2.stop();
    if let (Some(id), Some(m)) = (sink_id2, &mixer2) {
        m.detach_sink(id);
    }
    drop(mixer2);

    println!(
        "{:<30} | {:>7} | {:>7} | {:>7} | {:>7} | {:>7} | {:>7} | {:>6} | {:>7}",
        "Condition", "AvgFPS", "1% Low", "0.1%Low", "Avg ms", "P99 ms", "InP99.9", "CPU %", "RAM MB"
    );
    println!("{}", "-".repeat(114));
    for s in [&off, &gpu_on, &legacy_on] {
        println!(
            "{:<30} | {:>7.1} | {:>7.1} | {:>7.1} | {:>7.2} | {:>7.2} | {:>6.2}ms | {:>5.1}% | {:>6.1}",
            s.label,
            s.avg_fps,
            s.one_pct_low_fps,
            s.point_one_pct_low_fps,
            s.avg_ft_ms,
            s.p99_ft_ms,
            s.input_p999_jitter_ms,
            s.cpu_pct,
            s.ram_mb,
        );
        println!("   -> frames={} | input_max={:.2}ms | {}", s.frames, s.input_max_jitter_ms, s.stream_info);
    }

    let gpu_fps_delta_pct = ((gpu_on.avg_fps - off.avg_fps) / off.avg_fps) * 100.0;
    let gpu_1pct_delta_pct =
        ((gpu_on.one_pct_low_fps - off.one_pct_low_fps) / off.one_pct_low_fps) * 100.0;
    let leg_fps_delta_pct = ((legacy_on.avg_fps - off.avg_fps) / off.avg_fps) * 100.0;
    let leg_1pct_delta_pct =
        ((legacy_on.one_pct_low_fps - off.one_pct_low_fps) / off.one_pct_low_fps) * 100.0;
    println!(
        "DELTA vs STREAM OFF:  GPU-Direct Avg FPS {:+.2}% (1% Low {:+.2}%, FrameTime {:+.2} ms)",
        gpu_fps_delta_pct,
        gpu_1pct_delta_pct,
        gpu_on.avg_ft_ms - off.avg_ft_ms,
    );
    println!(
        "DELTA vs STREAM OFF:  Legacy CPU Avg FPS {:+.2}% (1% Low {:+.2}%, FrameTime {:+.2} ms)",
        leg_fps_delta_pct,
        leg_1pct_delta_pct,
        legacy_on.avg_ft_ms - off.avg_ft_ms,
    );
}

fn main() {
    let harness = GpuGameHarness::new();
    println!("GPU: {}", harness.adapter_name);

    // Scenario A: Competitive Valorant-style workload (~350 FPS, CPU-bound + ~45% GPU load)
    run_suite(
        &harness,
        "SCENARIO A: Valorant-Style Competitive Load (~350 FPS, CPU-bound + 50% GPU)",
        1,
        2400,
    );

    thread::sleep(Duration::from_millis(600));

    // Scenario B: Worst-case 100% GPU-saturated 3D shooter (~270 FPS, 100% RTX 3070 Ti load)
    run_suite(
        &harness,
        "SCENARIO B: Worst-Case 100% GPU-Bound 3D Load (~270 FPS, 100% GPU)",
        4,
        0,
    );
}
