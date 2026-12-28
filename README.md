# VantaCast

A featherweight, zero-input-delay Windows streaming and recording studio written 100% in Rust.

## Key Features
- **Zero-Input-Delay Hardware Pipeline:** Direct3D11 / Windows Graphics Capture + wgpu WGSL GPU compositor + Windows Media Foundation hardware H.264/AAC encoding (NVIDIA NVENC, AMD AMF, Intel QSV).
- **Gaming Mode:** Pauses UI preview rendering while streaming/recording for 0% UI GPU steal.
- **Dual-Canvas Multi-Streaming:** Stream `16:9` (Twitch, YouTube, Kick) and `9:16` vertical (TikTok) simultaneously from a single GPU texture upload with independent framing, crop, and aspect-preserving layout.
- **Unified Multi-Platform Chat + 1-Monitor Floating Chat HUD:**
  - Read Twitch, YouTube, Kick, and TikTok (via TikFinity bridge) live chat in one unified feed.
  - Native Win32 **zero-background transparent Chat HUD** with anti-aliased platform logos, free-roam drag & edge/corner resize, click-through lock, and `WDA_EXCLUDEFROMCAPTURE` (hidden from your stream).
- **Pre-Flight Broadcast Setup & Twitch Auto-Sync:** Set a shared title/genre or separate per-platform titles/genres before going live, with automatic Twitch Helix title/game/tag updates.
- **Local Recording & Save Last 30s:** Hardware-encoded MP4 recording and instant 30-second highlight buffer.
- **OBS-Style Docks + WASAPI Multi-Track Audio Mixer:** Add multiple microphones and desktop audio outputs with real-time level meters and noise gate.

## Quick Start (Prebuilt Binary)
1. Download `VantaCast.exe` from the latest GitHub Release.
2. Put `VantaCast.exe` in any folder (it stores its local config in `./config/studio.json` and recordings in `./recordings/`).
3. Double-click `VantaCast.exe` to launch — no installer or runtime dependencies required on Windows 10/11.

## Build From Source (Windows 10/11)
Requires Rust (stable MSVC toolchain):

```powershell
cargo build --release --bin VantaCast
.\target\release\VantaCast.exe
```

Run tests:

```powershell
cargo test --workspace
```
