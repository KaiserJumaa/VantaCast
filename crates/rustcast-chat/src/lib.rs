//! Unified multi-platform live chat & activity feed (Twitch + TikTok + YouTube + Kick) in pure Rust.

pub mod kick;
pub mod tiktok;
pub mod twitch;
pub mod youtube;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use thiserror::Error;

pub use kick::{clean_kick_emotes, normalize_kick_channel, parse_kick_messages_json};
pub use tiktok::{
    DEFAULT_TIKFINITY_WS_URL, normalize_tiktok_relay_url, parse_tiktok_bridge_json,
};
pub use twitch::{
    TWITCH_OAUTH_SCOPES, TwitchAuthFlowUpdate, TwitchBroadcastUpdate, TwitchEventSubAction,
    TwitchFollowAlertState, TwitchOAuthGrant, TwitchParsedLine, TwitchSyncResult,
    normalize_twitch_channel, parse_ttg_status_json, parse_twitch_eventsub_message,
    parse_twitch_irc_line, refresh_twitch_oauth_token, resolve_twitch_login_from_token,
    run_twitch_oauth_flow, sync_twitch_broadcast_info,
};
pub use youtube::{YouTubeTarget, normalize_youtube_target, parse_youtube_chat_response};

#[derive(Debug, Error)]
pub enum ChatError {
    #[error("invalid channel or target: {0}")]
    InvalidTarget(String),

    #[error("connection failed: {0}")]
    Connection(String),
}

/// Source platform for a unified chat message or activity event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChatPlatform {
    Twitch,
    TikTok,
    YouTube,
    Kick,
    System,
}

impl ChatPlatform {
    pub fn label(self) -> &'static str {
        match self {
            Self::Twitch => "Twitch",
            Self::TikTok => "TikTok",
            Self::YouTube => "YouTube",
            Self::Kick => "Kick",
            Self::System => "System",
        }
    }
}

/// Visual role badge carried on a live chat message (rendered as authentic platform icons).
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

/// Visual event category for Activity Feed cards.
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

/// One inline emote image span inside a chat message's `body` (inclusive Unicode char indices).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatEmoteSpan {
    pub start_char: usize,
    pub end_char: usize,
    pub url: String,
}

/// One chat message normalized across Twitch, TikTok, YouTube, and Kick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnifiedChatMessage {
    pub platform: ChatPlatform,
    pub author: String,
    pub author_rgb: [u8; 3],
    pub badges: Vec<ChatBadge>,
    pub body: String,
    pub emotes: Vec<ChatEmoteSpan>,
}

/// One creator activity feed event (sub, raid, follow, gift, Super Chat, live status).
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

/// Lightweight event sender that sets an atomic flag on real viewer messages/alerts
/// so the UI can sleep at pure 0.00 Hz SwapChain Presents behind fullscreen games until needed.
#[derive(Clone)]
pub(crate) struct ChatEventSender {
    tx: Sender<ChatEvent>,
    pending: Arc<AtomicBool>,
}

impl ChatEventSender {
    pub(crate) fn send(&self, ev: ChatEvent) -> Result<(), mpsc::SendError<ChatEvent>> {
        let should_wake = matches!(ev, ChatEvent::Message(_) | ChatEvent::Activity(_));
        let res = self.tx.send(ev);
        if res.is_ok() && should_wake {
            self.pending.store(true, Ordering::Release);
        }
        res
    }
}

struct WorkerSlot {
    stop_flag: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

/// Coordinates independent Twitch, TikTok (TikFinity), YouTube, and Kick chat connectors.
pub struct UnifiedChatManager {
    event_tx: ChatEventSender,
    event_rx: Receiver<ChatEvent>,
    pending_events: Arc<AtomicBool>,
    twitch_status: Arc<Mutex<PlatformConnectionState>>,
    twitch_follow_state: Arc<Mutex<TwitchFollowAlertState>>,
    tiktok_status: Arc<Mutex<PlatformConnectionState>>,
    youtube_status: Arc<Mutex<PlatformConnectionState>>,
    kick_status: Arc<Mutex<PlatformConnectionState>>,
    twitch_worker: Option<WorkerSlot>,
    twitch_outbound_tx: Option<Sender<String>>,
    twitch_can_send: bool,
    tiktok_worker: Option<WorkerSlot>,
    youtube_worker: Option<WorkerSlot>,
    kick_worker: Option<WorkerSlot>,
}

impl Default for UnifiedChatManager {
    fn default() -> Self {
        Self::new()
    }
}

impl UnifiedChatManager {
    pub fn new() -> Self {
        let (tx, event_rx) = mpsc::channel();
        let pending_events = Arc::new(AtomicBool::new(false));
        let event_tx = ChatEventSender {
            tx,
            pending: Arc::clone(&pending_events),
        };
        Self {
            event_tx,
            event_rx,
            pending_events,
            twitch_status: Arc::new(Mutex::new(PlatformConnectionState::Disconnected)),
            twitch_follow_state: Arc::new(Mutex::new(TwitchFollowAlertState::Inactive)),
            tiktok_status: Arc::new(Mutex::new(PlatformConnectionState::Disconnected)),
            youtube_status: Arc::new(Mutex::new(PlatformConnectionState::Disconnected)),
            kick_status: Arc::new(Mutex::new(PlatformConnectionState::Disconnected)),
            twitch_worker: None,
            twitch_outbound_tx: None,
            twitch_can_send: false,
            tiktok_worker: None,
            youtube_worker: None,
            kick_worker: None,
        }
    }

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
            Arc::clone(&self.twitch_follow_state),
            out_rx,
            Arc::clone(&stop_flag),
        )?;

        self.twitch_outbound_tx = Some(out_tx);
        self.twitch_worker = Some(WorkerSlot { stop_flag, handle });
        Ok(())
    }

    pub fn disconnect_twitch(&mut self) {
        self.twitch_outbound_tx.take();
        self.twitch_can_send = false;
        if let Some(slot) = self.twitch_worker.take() {
            // Non-blocking detach: never freeze the UI/compositor thread waiting on network timeouts!
            slot.stop_flag.store(true, Ordering::Release);
            drop(slot.handle);
        }
        // Swap to a fresh status Arc so the winding-down worker can never overwrite new state.
        self.twitch_status = Arc::new(Mutex::new(PlatformConnectionState::Disconnected));
        self.twitch_follow_state = Arc::new(Mutex::new(TwitchFollowAlertState::Inactive));
        let _ = self.event_tx.send(ChatEvent::Status {
            platform: ChatPlatform::Twitch,
            state: PlatformConnectionState::Disconnected,
        });
    }

    pub fn send_twitch_message(&self, body: &str) -> Result<(), ChatError> {
        let trimmed = body.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        if !self.twitch_can_send {
            return Err(ChatError::Connection(
                "Twitch is in read-only mode (add Twitch username + OAuth token in Settings to send)".to_owned(),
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

    /// 1-click TikTok Live chat connection via TikFinity local WebSocket relay (`ws://127.0.0.1:21213/`).
    pub fn connect_tiktok_relay(&mut self, relay_ws_url: &str) -> Result<(), ChatError> {
        self.disconnect_tiktok();
        let ws_url = normalize_tiktok_relay_url(relay_ws_url)?;
        let stop_flag = Arc::new(AtomicBool::new(false));
        let handle = tiktok::spawn_tiktok_worker(
            ws_url,
            self.event_tx.clone(),
            Arc::clone(&self.tiktok_status),
            Arc::clone(&stop_flag),
        )?;
        self.tiktok_worker = Some(WorkerSlot { stop_flag, handle });
        Ok(())
    }

    pub fn disconnect_tiktok(&mut self) {
        if let Some(slot) = self.tiktok_worker.take() {
            slot.stop_flag.store(true, Ordering::Release);
            drop(slot.handle);
        }
        self.tiktok_status = Arc::new(Mutex::new(PlatformConnectionState::Disconnected));
        let _ = self.event_tx.send(ChatEvent::Status {
            platform: ChatPlatform::TikTok,
            state: PlatformConnectionState::Disconnected,
        });
    }

    /// Connects to a YouTube Live stream chat (accepts `@handle`, live URL, or video ID).
    pub fn connect_youtube(&mut self, target_input: &str) -> Result<(), ChatError> {
        self.disconnect_youtube();
        let target = normalize_youtube_target(target_input)?;
        let label = target_input.trim().to_owned();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let handle = youtube::spawn_youtube_worker(
            label,
            target,
            self.event_tx.clone(),
            Arc::clone(&self.youtube_status),
            Arc::clone(&stop_flag),
        )?;
        self.youtube_worker = Some(WorkerSlot { stop_flag, handle });
        Ok(())
    }

    pub fn disconnect_youtube(&mut self) {
        if let Some(slot) = self.youtube_worker.take() {
            slot.stop_flag.store(true, Ordering::Release);
            drop(slot.handle);
        }
        self.youtube_status = Arc::new(Mutex::new(PlatformConnectionState::Disconnected));
        let _ = self.event_tx.send(ChatEvent::Status {
            platform: ChatPlatform::YouTube,
            state: PlatformConnectionState::Disconnected,
        });
    }

    /// Connects to a Kick channel's live chat (accepts channel slug or `kick.com/slug`).
    pub fn connect_kick(&mut self, channel_input: &str) -> Result<(), ChatError> {
        self.disconnect_kick();
        let slug = normalize_kick_channel(channel_input)?;
        let stop_flag = Arc::new(AtomicBool::new(false));
        let handle = kick::spawn_kick_worker(
            slug,
            self.event_tx.clone(),
            Arc::clone(&self.kick_status),
            Arc::clone(&stop_flag),
        )?;
        self.kick_worker = Some(WorkerSlot { stop_flag, handle });
        Ok(())
    }

    pub fn disconnect_kick(&mut self) {
        if let Some(slot) = self.kick_worker.take() {
            slot.stop_flag.store(true, Ordering::Release);
            drop(slot.handle);
        }
        self.kick_status = Arc::new(Mutex::new(PlatformConnectionState::Disconnected));
        let _ = self.event_tx.send(ChatEvent::Status {
            platform: ChatPlatform::Kick,
            state: PlatformConnectionState::Disconnected,
        });
    }

    /// Shared atomic flag set ONLY when a real chat message or viewer interaction arrives
    /// (enables pure 0.00 Hz SwapChain sleep behind games with instant event-driven wakeup!).
    pub fn pending_events_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.pending_events)
    }

    pub fn drain_events(&self) -> Vec<ChatEvent> {
        self.pending_events.store(false, Ordering::Release);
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

    pub fn twitch_follow_state(&self) -> TwitchFollowAlertState {
        self.twitch_follow_state
            .lock()
            .map(|g| g.clone())
            .unwrap_or(TwitchFollowAlertState::Inactive)
    }

    pub fn tiktok_status(&self) -> PlatformConnectionState {
        self.tiktok_status
            .lock()
            .map(|g| g.clone())
            .unwrap_or(PlatformConnectionState::Disconnected)
    }

    pub fn youtube_status(&self) -> PlatformConnectionState {
        self.youtube_status
            .lock()
            .map(|g| g.clone())
            .unwrap_or(PlatformConnectionState::Disconnected)
    }

    pub fn kick_status(&self) -> PlatformConnectionState {
        self.kick_status
            .lock()
            .map(|g| g.clone())
            .unwrap_or(PlatformConnectionState::Disconnected)
    }
}

impl Drop for UnifiedChatManager {
    fn drop(&mut self) {
        for slot in [
            self.twitch_worker.take(),
            self.tiktok_worker.take(),
            self.youtube_worker.take(),
            self.kick_worker.take(),
        ]
        .into_iter()
        .flatten()
        {
            slot.stop_flag.store(true, Ordering::Release);
            drop(slot.handle);
        }
    }
}

pub(crate) fn set_status(
    slot: &Arc<Mutex<PlatformConnectionState>>,
    tx: &ChatEventSender,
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
