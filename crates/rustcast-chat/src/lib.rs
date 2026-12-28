//! Unified multi-platform live chat & activity feed (Twitch + TikTok) in pure Rust.
//!
//! Designed for zero game/UI overhead:
//! - Background threads own TLS WebSocket/HTTP connections.
//! - UI polls `UnifiedChatManager::drain_events()` without blocking or allocating when idle.
//! - Zero emojis: platform tags (`TW` / `TT`) and role pills (`MOD` / `SUB` / `VIP`) are plain text.

pub mod tiktok;
pub mod twitch;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use thiserror::Error;

pub use tiktok::{normalize_tiktok_username, parse_tiktok_bridge_json};
pub use twitch::{TwitchParsedLine, normalize_twitch_channel, parse_twitch_irc_line};

#[derive(Debug, Error)]
pub enum ChatError {
    #[error("invalid channel or username: {0}")]
    InvalidTarget(String),

    #[error("connection failed: {0}")]
    Connection(String),
}

/// Source platform for a unified chat message or activity event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChatPlatform {
    Twitch,
    TikTok,
    System,
}

impl ChatPlatform {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Twitch => "TW",
            Self::TikTok => "TT",
            Self::System => "SYS",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Twitch => "Twitch",
            Self::TikTok => "TikTok",
            Self::System => "System",
        }
    }
}

/// Visual role badge carried on a live chat message (rendered as authentic Twitch/TikTok icons).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChatBadge {
    Broadcaster,
    Moderator,
    Vip,
    Subscriber,
    Founder,
    Prime,
    Bits,
}

/// Visual event category for Activity Feed cards (Sub, Gift Sub, Bits, Raid, TikTok Gift, Follow).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActivityKind {
    Sub,
    GiftSub,
    Bits,
    Raid,
    Follow,
    TikTokGift,
    TikTokLike,
    System,
}

/// One chat message normalized across Twitch and TikTok.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnifiedChatMessage {
    pub platform: ChatPlatform,
    pub author: String,
    pub author_rgb: [u8; 3],
    pub badges: Vec<ChatBadge>,
    pub body: String,
}

/// One creator activity feed event (sub, raid, follow, gift, live status).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnifiedActivityEvent {
    pub platform: ChatPlatform,
    pub kind: ActivityKind,
    pub user: String,
    pub action: String,
    pub age: String,
}

/// Live connection state for one chat platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlatformConnectionState {
    Disconnected,
    Connecting,
    Connected(String),
    Error(String),
}

/// Event emitted from background chat threads into the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatEvent {
    Message(UnifiedChatMessage),
    Activity(UnifiedActivityEvent),
    Status {
        platform: ChatPlatform,
        state: PlatformConnectionState,
    },
}

struct WorkerSlot {
    stop_flag: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

/// Coordinates independent Twitch and TikTok chat connectors and merges their events.
pub struct UnifiedChatManager {
    event_tx: Sender<ChatEvent>,
    event_rx: Receiver<ChatEvent>,
    twitch_status: Arc<Mutex<PlatformConnectionState>>,
    tiktok_status: Arc<Mutex<PlatformConnectionState>>,
    twitch_worker: Option<WorkerSlot>,
    twitch_outbound_tx: Option<Sender<String>>,
    twitch_can_send: bool,
    tiktok_worker: Option<WorkerSlot>,
}

impl Default for UnifiedChatManager {
    fn default() -> Self {
        Self::new()
    }
}

impl UnifiedChatManager {
    pub fn new() -> Self {
        let (event_tx, event_rx) = mpsc::channel();
        Self {
            event_tx,
            event_rx,
            twitch_status: Arc::new(Mutex::new(PlatformConnectionState::Disconnected)),
            tiktok_status: Arc::new(Mutex::new(PlatformConnectionState::Disconnected)),
            twitch_worker: None,
            twitch_outbound_tx: None,
            twitch_can_send: false,
            tiktok_worker: None,
        }
    }

    /// Connects to a Twitch channel over TLS IRC WebSocket (`wss://irc-ws.chat.twitch.tv:443`).
    /// If `oauth_token` is `None` or empty, connects in zero-login read-only (`justinfan`) mode.
    pub fn connect_twitch(
        &mut self,
        channel: &str,
        username: Option<&str>,
        oauth_token: Option<&str>,
    ) -> Result<(), ChatError> {
        self.disconnect_twitch();

        let normalized = normalize_twitch_channel(channel)?;
        let token = oauth_token
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|t| {
                if t.starts_with("oauth:") {
                    t.to_owned()
                } else {
                    format!("oauth:{t}")
                }
            });
        let user = username
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|u| u.to_ascii_lowercase());

        self.twitch_can_send = token.is_some() && user.is_some();

        let stop_flag = Arc::new(AtomicBool::new(false));
        let (out_tx, out_rx) = mpsc::channel::<String>();
        let handle = twitch::spawn_twitch_worker(
            normalized,
            user,
            token,
            self.event_tx.clone(),
            Arc::clone(&self.twitch_status),
            out_rx,
            Arc::clone(&stop_flag),
        )?;

        self.twitch_outbound_tx = Some(out_tx);
        self.twitch_worker = Some(WorkerSlot { stop_flag, handle });
        Ok(())
    }

    /// Disconnects the active Twitch chat worker if running.
    pub fn disconnect_twitch(&mut self) {
        self.twitch_outbound_tx.take();
        self.twitch_can_send = false;
        if let Some(slot) = self.twitch_worker.take() {
            slot.stop_flag.store(true, Ordering::Release);
            let _ = slot.handle.join();
        }
        set_status(
            &self.twitch_status,
            &self.event_tx,
            ChatPlatform::Twitch,
            PlatformConnectionState::Disconnected,
        );
    }

    /// Sends a message to the connected Twitch channel (requires OAuth token + username).
    pub fn send_twitch_message(&self, body: &str) -> Result<(), ChatError> {
        let trimmed = body.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        if !self.twitch_can_send {
            return Err(ChatError::Connection(
                "Twitch is in read-only mode (add your Twitch username + OAuth token in Settings to send)".to_owned(),
            ));
        }
        if let Some(tx) = &self.twitch_outbound_tx {
            tx.send(trimmed.to_owned())
                .map_err(|_| ChatError::Connection("Twitch chat worker closed".to_owned()))?;
            Ok(())
        } else {
            Err(ChatError::Connection("Twitch chat is not connected".to_owned()))
        }
    }

    pub fn can_send_twitch(&self) -> bool {
        self.twitch_can_send && self.twitch_worker.is_some()
    }

    /// Connects to a TikTok Live room (`@username`) and optional local/custom WebSocket bridge.
    pub fn connect_tiktok(
        &mut self,
        username: &str,
        bridge_ws_url: Option<&str>,
    ) -> Result<(), ChatError> {
        self.disconnect_tiktok();

        let normalized = normalize_tiktok_username(username)?;
        let bridge = bridge_ws_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let stop_flag = Arc::new(AtomicBool::new(false));
        let handle = tiktok::spawn_tiktok_worker(
            normalized,
            bridge,
            self.event_tx.clone(),
            Arc::clone(&self.tiktok_status),
            Arc::clone(&stop_flag),
        )?;

        self.tiktok_worker = Some(WorkerSlot { stop_flag, handle });
        Ok(())
    }

    /// Disconnects the active TikTok live chat worker if running.
    pub fn disconnect_tiktok(&mut self) {
        if let Some(slot) = self.tiktok_worker.take() {
            slot.stop_flag.store(true, Ordering::Release);
            let _ = slot.handle.join();
        }
        set_status(
            &self.tiktok_status,
            &self.event_tx,
            ChatPlatform::TikTok,
            PlatformConnectionState::Disconnected,
        );
    }

    /// Drains all waiting unified chat/activity/status events without blocking.
    pub fn drain_events(&self) -> Vec<ChatEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.event_rx.try_recv() {
            out.push(ev);
        }
        out
    }

    pub fn twitch_status(&self) -> PlatformConnectionState {
        self.twitch_status
            .lock()
            .map(|g| g.clone())
            .unwrap_or(PlatformConnectionState::Disconnected)
    }

    pub fn tiktok_status(&self) -> PlatformConnectionState {
        self.tiktok_status
            .lock()
            .map(|g| g.clone())
            .unwrap_or(PlatformConnectionState::Disconnected)
    }
}

impl Drop for UnifiedChatManager {
    fn drop(&mut self) {
        if let Some(slot) = self.twitch_worker.take() {
            slot.stop_flag.store(true, Ordering::Release);
            let _ = slot.handle.join();
        }
        if let Some(slot) = self.tiktok_worker.take() {
            slot.stop_flag.store(true, Ordering::Release);
            let _ = slot.handle.join();
        }
    }
}

pub(crate) fn set_status(
    slot: &Arc<Mutex<PlatformConnectionState>>,
    tx: &Sender<ChatEvent>,
    platform: ChatPlatform,
    state: PlatformConnectionState,
) {
    let changed = if let Ok(mut guard) = slot.lock() {
        if *guard == state {
            false
        } else {
            *guard = state.clone();
            true
        }
    } else {
        true
    };
    if changed {
        let _ = tx.send(ChatEvent::Status { platform, state });
    }
}
