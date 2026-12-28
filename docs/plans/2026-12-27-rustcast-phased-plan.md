# RustCast — Phased Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use `superpowers:subagent-driven-development` (recommended) or `superpowers:executing-plans` to implement each phase task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build **RustCast**, a featherweight, potato-PC-friendly Windows capture, recording, and streaming app written 100% in Rust—engineered specifically for **zero in-game input delay**, **zero FPS drops**, and tiny RAM/CPU overhead (< 50 MB RAM, < 2% CPU) across low-end integrated GPUs up to an RTX 3070 Ti.

**Architecture:** Modular pure-Rust Cargo workspace (no Electron, no Qt, no `libobs` bloat, no garbage-collector pauses) separating shared types/timing (`rustcast-core`), Windows Graphics Capture (`rustcast-capture`), lightweight GPU scene compositing (`rustcast-compositor` via `wgpu`), low-latency WASAPI audio mixing (`rustcast-audio`), universal hardware encoding (`rustcast-encode`: NVIDIA NVENC, AMD AMF, Intel QuickSync), recording & Twitch/YouTube/Kick RTMP streaming (`rustcast-output`), and a featherweight native UI (`rustcast-app` via `eframe`/`egui` on `wgpu`). Frames flow through single-slot latest-frame handoffs with pre-allocated reusable buffers, and **Gaming Mode (Pause Preview)** drops UI GPU usage to ~0% while you play so the game's render & input pipeline is never disturbed.

**Tech Stack:** Rust (stable MSVC, edition 2024), `eframe`/`egui` (`wgpu` backend), `wgpu`, `windows-capture` (Windows Graphics Capture API), `wasapi` + `ringbuf`, Hardware Encoding (NVENC / AMF / QuickSync), RTMP / RTMPS (Twitch, YouTube, Kick).

## Global Constraints

- **Target OS:** Windows 10/11 x64 (`x86_64-pc-windows-msvc`), tuned for both low-spec PCs (Intel iGPU / older GTX/RX cards) and high-end GPUs (RTX 3070 Ti).
- **Zero Input Delay & Performance Budgets:**
  - Target **< 50 MB RAM**, **< 2% CPU**, and **0% wasted GPU work** when minimized or in **Gaming Mode (Preview Paused)** so in-game FPS, frame pacing (1% lows), and mouse/keyboard input delay stay untouched.
  - Zero-allocation hot loops on capture/audio/encode threads (reuse buffers, never trigger frame-pacing spikes).
  - Never starve game threads: keep capture/network workers lightweight and bounded; drop stale frames rather than backing up memory or CPU.
  - Stream mirror delay is not a priority—optimize encoding/streaming strictly for **minimum game impact** and crisp quality over standard **RTMP / RTMPS**.
- **Storage Split:**
  - `C:` (Samsung NVMe SSD, ~12.4 GB free): Rust compiler toolchain (`rustc`/`cargo`) only—never bloat `C:` with large caches, SDKs, or build targets.
  - `D:` (1 TB HDD, ~98.8 GB free): Project repo (`D:\Projects\rustcast`), Cargo build `target/`, Cargo crate cache (`D:\DevTools\cargo-cache`), Visual Studio Build Tools (`D:\DevTools\VSBuildTools`), and recordings (`D:\Projects\rustcast\recordings`).
- **Low-Latency Rule:** Never buffer unbounded video frames in memory; use latest-frame / single-slot drop-oldest handoffs so latency stays flat under load.
- **No Electron / No Qt / No `libobs`:** 100% native Rust engine and UI.
- **UI & Aesthetics Rules:**
  - **Hybrid Layout:** Classic OBS bottom docks (`Scenes`, `Sources`, `Audio Mixer`, `Controls`) beneath the main preview canvas, paired with a **collapsible right-hand Creator Sidebar** (`Activity Feed` + `Live Chat`) and a top telemetry bar with a 1-click **Gaming Mode (Pause Preview)** toggle.
  - **Zero Emojis:** Never use emoji characters anywhere in the UI; draw crisp 1.5px monochrome vector icons (`egui::Painter` or bundled Lucide/Phosphor icon font).
  - **Pro Typography:** Clean geometric UI font (Inter / Segoe UI Variable) paired with tabular monospace (`JetBrains Mono` / `Cascadia Mono`) for all live counters (FPS, ms, dB, bitrate) so numbers never jitter.
- **Milestone Discipline:** Every phase produces a runnable, testable desktop app with measurable performance metrics (FPS, frame time, RAM, capture-to-display latency).

## Review Focus

- **Display scaling & non-standard resolutions (e.g., 1440p, 4K, ultrawide, 125%/150% DPI):** Capture dimensions and preview aspect ratio must never crash, stretch awkwardly, or panic on row-pitch padding.
- **Capture target disappears (window closed, monitor unplugged, UAC screen, sleep/resume):** Capture thread must stop or pause cleanly and report an error to the UI instead of panicking the app.
- **Backpressure when UI or encoder is slower than capture:** Drop stale frames cleanly (latest-frame mailbox) rather than growing RAM or introducing multi-second lag.
- **Invalid/empty frame buffers or zero dimensions:** `VideoFrame` validation rejects zero-sized or mismatched-byte buffers before GPU upload.
- **Clean shutdown on window close:** Closing the window cleanly stops capture/audio/encode threads without hanging or leaking OS capture sessions.

---

## Storage & Workspace Map

```text
D:\Projects\rustcast\
├── Cargo.toml                     # Workspace root
├── docs\plans\                    # Phased plans & architecture notes
└── crates\
    ├── rustcast-core\             # Phase 1: Shared types, latest-frame mailbox, FPS/latency stats
    ├── rustcast-capture\          # Phase 1: Windows Graphics Capture (monitors -> windows)
    ├── rustcast-app\              # Phase 1+: Native egui/wgpu desktop GUI
    ├── rustcast-compositor\       # Phase 2: wgpu GPU scene compositor & shaders
    ├── rustcast-audio\            # Phase 3: WASAPI desktop loopback + mic mixer
    ├── rustcast-encode\           # Phase 4: NVENC hardware H.264/HEVC + Opus/AAC encoding
    └── rustcast-output\           # Phase 4–5: Crash-safe MKV/MP4 recorder + WHIP (WebRTC) & RTMP
```

---

## Phase 0: Environment & Toolchain Verification (Ready to Run)

**Deliverable:** A working Rust + MSVC C++ toolchain on Windows where `cargo test` and `cargo run` succeed cleanly on `D:\Projects\rustcast`.

- [x] **Step 0.1:** Install Rust (`rustup`, `rustc 1.101.0`, `cargo 1.101.0`) onto the NVMe SSD (`C:\Users\PC\.rustup`).
- [x] **Step 0.2:** Create workspace at `D:\Projects\rustcast`, initialize Git (`main`), and redirect `%USERPROFILE%\.cargo\registry` and `%USERPROFILE%\.cargo\git` to `D:\DevTools\cargo-cache` via NTFS junctions.
- [x] **Step 0.3:** Run `D:\DevTools\install-vs-build-tools.ps1` (accept UAC prompt) to install Visual Studio 2022 C++ Build Tools + Windows SDK into `D:\DevTools\VSBuildTools` (cache in `D:\DevTools\VSCache`).
- [x] **Step 0.4:** Verify toolchain builds and passes tests:
  - Run: `cd D:\Projects\rustcast; cargo test --workspace; cargo run -p rustcast-app`
  - Expected: `video_frame_validation_checks_rgba_byte_length ... ok` and log line `RustCast starter workspace initialized`.
- [x] **Step 0.5:** Commit initial workspace (`git add . && git commit -m "chore: initialize rustcast workspace and phased plan"`).

---

## Phase 1: Live 60 FPS Screen Preview App (MVP #1)

**Goal:** Open a native Rust window showing your live Windows monitor at 60 FPS with a monitor picker, Start/Stop button, and a live FPS + capture-to-preview latency HUD.

### Task 1.1: Lock-Free Latest-Frame Mailbox & Latency Metrics (`rustcast-core`)

**Files:**
- Modify: `crates/rustcast-core/src/lib.rs`
- Create: `crates/rustcast-core/src/mailbox.rs`
- Create: `crates/rustcast-core/src/metrics.rs`

**Interfaces:**
- Produces:
  - `LatestFrameMailbox::new() -> (FrameProducer, FrameConsumer)`
  - `FrameProducer::publish(&self, frame: VideoFrame)` (overwrites unread stale frame, increments `dropped_count`)
  - `FrameConsumer::take_latest(&self) -> Option<VideoFrame>`
  - `FrameConsumer::dropped_count(&self) -> u64`
  - `PipelineMetrics::record_frame(&mut self, capture_to_display_ms: f64)`
  - `PipelineMetrics::fps(&self) -> f64`, `PipelineMetrics::avg_latency_ms(&self) -> f64`

- [x] **Step 1:** Write unit tests in `crates/rustcast-core/src/mailbox.rs` verifying:
  - publishing 3 frames before taking returns only the 3rd (newest) frame and reports `dropped_count() == 2`
  - taking from an empty mailbox returns `None`
  - invalid/zero-dimension frames are rejected
- [x] **Step 2:** Run `cargo test -p rustcast-core` and confirm tests fail before implementation.
- [x] **Step 3:** Implement `LatestFrameMailbox` (using `Arc<Mutex<Option<VideoFrame>>>` + `AtomicU64` drop counter, zero heap queue growth) and `PipelineMetrics` (rolling 60-sample window).
- [x] **Step 4:** Run `cargo test -p rustcast-core` and confirm all tests pass.
- [x] **Step 5:** Commit: `git commit -m "feat(core): add latest-frame mailbox and pipeline metrics"`.

### Task 1.2: Windows Graphics Capture Crate (`rustcast-capture`)

**Files:**
- Modify: `Cargo.toml` (add `crates/rustcast-capture` to workspace members)
- Create: `crates/rustcast-capture/Cargo.toml` (depends on `rustcast-core`, `windows-capture`, `thiserror`, `tracing`)
- Create: `crates/rustcast-capture/src/lib.rs`

**Interfaces:**
- Consumes: `rustcast_core::{CaptureSource, FrameProducer, VideoFrame}`
- Produces:
  - `list_monitors() -> Result<Vec<CaptureSource>, CaptureError>`
  - `CaptureSession::start_monitor(monitor_index: usize, producer: FrameProducer) -> Result<CaptureSession, CaptureError>`
  - `CaptureSession::stop(self)` (cleanly stops capture thread on button click or `Drop`)
  - `convert_bgra_to_rgba(src: &[u8], dst: &mut Vec<u8>)` (pure helper function, unit-tested without GPU)

- [x] **Step 1:** Write unit tests in `crates/rustcast-capture/src/lib.rs` for `convert_bgra_to_rgba` (verifying B/R swap, alpha preservation, and non-4-aligned input rejection) and `list_monitors()` returning at least 1 monitor with non-zero dimensions.
- [x] **Step 2:** Run `cargo test -p rustcast-capture` to verify failure before implementation.
- [x] **Step 3:** Implement `list_monitors()`, `convert_bgra_to_rgba()`, and `CaptureSession` backed by `windows_capture::capture::GraphicsCaptureApiHandler` (using `frame.buffer()?.as_nopadding_buffer(...)`, stamping `Instant::now()`, and publishing into `FrameProducer`). Ensure `Drop` signals clean stop so the window never hangs on close.
- [x] **Step 4:** Run `cargo test -p rustcast-capture` and verify all tests pass.
- [x] **Step 5:** Commit: `git commit -m "feat(capture): add Windows Graphics Capture monitor session"`.

### Task 1.3: Native `egui`/`wgpu` Live Preview Window (`rustcast-app`)

**Files:**
- Modify: `crates/rustcast-app/Cargo.toml` (add `eframe` with `wgpu` feature, `egui`, `rustcast-capture`)
- Modify: `crates/rustcast-app/src/main.rs`
- Create: `crates/rustcast-app/src/app.rs`

**Interfaces:**
- Consumes: `rustcast_core::{CaptureSource, LatestFrameMailbox, PipelineMetrics}`, `rustcast_capture::{list_monitors, CaptureSession}`
- Produces: `RustCastApp` implementing `eframe::App`

- [x] **Step 1:** Add unit test in `crates/rustcast-app/src/app.rs` for aspect-ratio fit calculation `fit_rect_preserving_aspect(available: [f32; 2], frame: [u32; 2]) -> [f32; 2]` (testing 16:9, ultrawide 21:9, and zero-size safety).
- [x] **Step 2:** Run `cargo test -p rustcast-app` to verify failure.
- [x] **Step 3:** Implement `RustCastApp`:
  - Top bar: Monitor dropdown, **Start / Stop Capture** button, **Gaming Mode (Pause Preview)** toggle (stops UI texture uploads/repaints while keeping capture alive for zero GPU overhead), live **FPS**, **Latency (ms)**, and **Dropped Frames** counters.
  - Center canvas: Aspect-ratio-preserving live texture updated via `egui::TextureHandle::set` whenever `consumer.take_latest()` yields a frame; zero idle repaints when not capturing or in Gaming Mode.
  - Clean shutdown: `Drop` stops active `CaptureSession`.
- [x] **Step 4:** Run `cargo test --workspace` and `cargo run --release -p rustcast-app`.
  - Expected: Native dark window opens instantly (<100 ms), selecting your monitor and clicking **Start Capture** shows smooth 60 FPS live preview with low single-digit millisecond capture-to-display latency.
- [x] **Step 5:** Commit: `git commit -m "feat(app): add native egui/wgpu live screen preview"`.

---

## Phase 2: Zero-Copy GPU Scene Compositor & Overlays (MVP #2)

**Goal:** Replace CPU frame copies with a pure GPU scene compositor (`wgpu`) supporting multiple layers (monitors, windows, webcam, images, text) with drag/resize/crop—OBS-style scenes with minimal CPU usage.

- [x] **Step 2.1:** Create `crates/rustcast-compositor` with a `wgpu` offscreen RGBA8 canvas (1920x1080 @ 60 FPS) registered directly into `egui` via `egui_wgpu::Renderer::register_native_texture`.
- [x] **Step 2.2:** Add **Window Capture** (`list_windows` + `CaptureSession::start_window`) alongside Monitor Capture in `rustcast-capture` (D3D11 zero-copy handle handoff pairs with hardware encoding in Phase 4).
- [x] **Step 2.3:** Add `Scene` and `Layer` models (position, scale, opacity, corner radius, z-order, visibility toggle, 16:9 + 9:16 presets) in `rustcast-core`.
- [x] **Step 2.4:** Add PNG/JPG/WebP image overlay loading (`image`), solid color backdrops, and GPU WGSL shader effects (anti-aliased rounded corners & alpha blending).
- [x] **Step 2.5:** Add interactive Scene & Source panels (`+` Add Source modal, `-` Remove, eye visibility toggle, z-order) + live drag-to-move/scale on canvas in `rustcast-app`, plus a 1-click **16:9 / 9:16 Vertical Canvas** toggle for TikTok.

---

## Phase 3: Ultra-Low-Latency Audio Engine (MVP #3)

**Goal:** Capture game/desktop audio + microphone with minimal buffer latency and mix them cleanly in real time.

- [x] **Step 3.1:** Create `crates/rustcast-audio` using Windows **WASAPI** (shared-mode loopback for desktop/game audio + input device capture for mic, with multi-device selection and dynamic `+ Mic` / `+ Audio` tracks).
- [x] **Step 3.2:** Route each audio source through a lock-free SPSC ring buffer (`ringbuf`) into a dedicated real-time 48 kHz stereo mixer thread (zero allocations on the audio callback thread).
- [x] **Step 3.3:** Add per-track gain/volume, mute, live peak dB meters, Master Output meter, soft limiter, and per-mic Noise Gate (-38 dB).
- [x] **Step 3.4:** Align audio & video packets onto a single shared monotonic `MasterClock` (`Instant` origin) so A/V drift stays under ±5 ms over hours.

---

## Phase 4: Hardware Encoding (NVENC / AMF / QuickSync) & Local Recording (MVP #4)

**Goal:** Encode composited video on dedicated GPU silicon (**NVIDIA NVENC**, **AMD AMF**, or **Intel QuickSync**) with **zero game FPS/input-delay impact** even on low-spec PCs, and write crash-safe recordings + instant replay clips to `D:\Projects\rustcast\recordings`.

- [x] **Step 4.1:** Create `crates/rustcast-encode` supporting hardware H.264 encoding across **NVIDIA NVENC**, **AMD AMF**, and **Intel QuickSync** via Windows Media Foundation (`MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS` + `MF_LOW_LATENCY`, auto-detected `NVIDIA H.264 Encoder MFT` on RTX 3070 Ti) plus 48 kHz stereo **AAC** audio encoding.
- [x] **Step 4.2:** Add non-blocking double-buffered GPU canvas readback (`CanvasReadback` in `rustcast-compositor`) + zero-allocation BT.709 `rgba_to_nv12` conversion so encoding never stalls the GPU render pipeline.
- [x] **Step 4.3:** Create `crates/rustcast-output` with background `RecordingSession` writing standard playable `.mp4` files (video + mixed audio) to `D:\Projects\rustcast\recordings`.
- [x] **Step 4.4:** Wire **Start/Stop Recording** controls and **Replay Buffer / Save Replay Clip** into `rustcast-app` with live hardware encoder telemetry in the status strip.

---

## Phase 5: Multi-Stream RTMP/RTMPS & Unified Multi-Platform Chat (Twitch + TikTok) (MVP #5)

**Goal:** Multi-stream simultaneously to **Twitch, TikTok, YouTube, and Kick** with zero extra GPU encoding load (encode once, fan out packets to every RTMP target), and merge **Twitch + TikTok Live Chat & Activity Feed** into the right-hand Creator Rail with crisp `TW` / `TT` platform badges.

- [x] **Step 5.1:** Add native **Multi-Stream RTMP / RTMPS fan-out** (`rml_rtmp` + lightweight FLV muxer) so one hardware-encoded stream fans out simultaneously to multiple targets (Twitch + TikTok + YouTube + Kick), with optional dual-encode support when 9:16 Vertical TikTok output is enabled.
- [x] **Step 5.2:** Add per-target non-blocking upload buffers + automatic reconnect so one platform lagging never stalls your other streams or your game.
- [x] **Step 5.3:** Build `crates/rustcast-chat` — lightweight pure-Rust **Unified Chat & Events** engine combining:
  - **Twitch IRC over TLS** (`wss://irc-ws.chat.twitch.tv:443`) for live chat + replies
  - **TikTok Live WebSocket** for live comments, follows, likes, and gifts
  - Crisp color-coded platform badges (`TW` purple / `TT` crimson) on every chat message & activity event, plus `All | TW | TT` quick filter pills in the Creator Rail.
- [x] **Step 5.4:** Add live telemetry bar in `rustcast-app`: per-target upload bitrate (kbps), encoder time (ms), dropped frames, and live platform status pills.

---

## Phase 6: Streamlabs-Style Features & Release Polish (MVP #6)

**Goal:** Make it a daily-driver streaming studio without Electron bloat.

- [x] **Step 6.1:** Global hotkeys (switch scenes `Ctrl+Shift+F1..F4`, mute mic `Ctrl+Shift+M`, toggle recording `Ctrl+Shift+R`, save last 30s clip `Ctrl+Shift+S`, Gaming Mode `Ctrl+Shift+G`).
- [x] **Step 6.2:** External extension / OBS Browser Source URL importer (`rustcast-extensions` using Windows' built-in Edge headless transparent renderer + 60 FPS Live Window mode, zero bundled Chromium bloat) and authentic Twitch/TikTok platform logos & role/event badges.
- [x] **Step 6.3:** Automatic JSON profile & settings persistence (`D:\Projects\rustcast\config\studio.json`) + 1-click TikFinity auto-connect with explicit performance notice.
- [x] **Step 6.4:** Original branding & naming pass — verified unused streaming names and rebranded binary, window title, UI, and recordings to **VantaCast** (`VantaCast.exe`).
- [x] **Step 6.5:** Release packaging (`cargo build --release --bin VantaCast` with thin LTO) and live RAM/CPU/binary benchmark vs OBS Studio.
