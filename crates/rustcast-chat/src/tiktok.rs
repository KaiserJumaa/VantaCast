//! TikTok Live chat & events connector via local TikFinity WebSocket relay (`ws://127.0.0.1:21213/`).

use crate::{
    ActivityKind, ChatError, ChatEvent, ChatPlatform, PlatformConnectionState,
    UnifiedActivityEvent, UnifiedChatMessage, set_status,
};
use std::io;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, connect};

pub const DEFAULT_TIKFINITY_WS_URL: &str = "ws://127.0.0.1:21213/";
const DEFAULT_TIKTOK_RGB: [u8; 3] = [254, 44, 85];

/// Validates a TikFinity / local WebSocket relay URL (`ws://` or `wss://`).
pub fn normalize_tiktok_relay_url(input: &str) -> Result<String, ChatError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(DEFAULT_TIKFINITY_WS_URL.to_owned());
    }
    if !(trimmed.starts_with("ws://") || trimmed.starts_with("wss://")) {
        return Err(ChatError::InvalidTarget(
            "TikFinity WS relay must start with ws:// or wss://".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// Parses a JSON event line from TikFinity / local TikTok Live WebSocket relay
/// into a `ChatEvent::Message` or `ChatEvent::Activity`.
pub fn parse_tiktok_bridge_json(payload: &str) -> Option<ChatEvent> {
    let val: serde_json::Value = serde_json::from_str(payload).ok()?;
    let event_type = val
        .get("event")
        .or_else(|| val.get("type"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("chat")
        .to_ascii_lowercase();

    let data = val.get("data").unwrap_or(&val);
    let user = data
        .get("nickname")
        .or_else(|| data.get("uniqueId"))
        .or_else(|| data.get("user"))
        .or_else(|| data.get("author"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("TikTok Viewer")
        .to_owned();

    match event_type.as_str() {
        "chat" | "comment" | "message" => {
            let body = data
                .get("comment")
                .or_else(|| data.get("message"))
                .or_else(|| data.get("body"))
                .and_then(serde_json::Value::as_str)?
                .trim()
                .to_owned();
            if body.is_empty() {
                return None;
            }
            Some(ChatEvent::Message(UnifiedChatMessage {
                platform: ChatPlatform::TikTok,
                author: user,
                author_rgb: DEFAULT_TIKTOK_RGB,
                badges: Vec::new(),
                body,
                emotes: Vec::new(),
            }))
        }
        "gift" => {
            let gift = data
                .get("giftName")
                .or_else(|| data.get("gift"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("a Gift");
            Some(ChatEvent::Activity(UnifiedActivityEvent {
                platform: ChatPlatform::TikTok,
                kind: ActivityKind::TikTokGift,
                user,
                action: format!("sent {gift} on TikTok"),
                age: "now".to_owned(),
            }))
        }
        "follow" => Some(ChatEvent::Activity(UnifiedActivityEvent {
            platform: ChatPlatform::TikTok,
            kind: ActivityKind::Follow,
            user,
            action: "followed on TikTok".to_owned(),
            age: "now".to_owned(),
        })),
        "like" => Some(ChatEvent::Activity(UnifiedActivityEvent {
            platform: ChatPlatform::TikTok,
            kind: ActivityKind::TikTokLike,
            user,
            action: "liked the TikTok Live".to_owned(),
            age: "now".to_owned(),
        })),
        _ => None,
    }
}

pub(crate) fn spawn_tiktok_worker(
    ws_url: String,
    event_tx: crate::ChatEventSender,
    status_slot: Arc<Mutex<PlatformConnectionState>>,
    stop_flag: Arc<AtomicBool>,
) -> Result<JoinHandle<()>, ChatError> {
    thread::Builder::new()
        .name("rustcast-chat-tt".to_owned())
        .spawn(move || {
            run_tiktok_ws_bridge(ws_url, event_tx, status_slot, stop_flag);
        })
        .map_err(|e| ChatError::Connection(e.to_string()))
}

fn run_tiktok_ws_bridge(
    ws_url: String,
    event_tx: crate::ChatEventSender,
    status_slot: Arc<Mutex<PlatformConnectionState>>,
    stop_flag: Arc<AtomicBool>,
) {
    while !stop_flag.load(Ordering::Acquire) {
        set_status(
            &status_slot,
            &event_tx,
            ChatPlatform::TikTok,
            PlatformConnectionState::Connecting,
        );

        match connect(ws_url.as_str()) {
            Ok((mut ws, _)) => {
                set_ws_read_timeout(ws.get_ref(), Some(Duration::from_millis(120)));
                set_status(
                    &status_slot,
                    &event_tx,
                    ChatPlatform::TikTok,
                    PlatformConnectionState::Connected("TikFinity Relay".to_owned()),
                );

                loop {
                    if stop_flag.load(Ordering::Acquire) {
                        let _ = ws.close(None);
                        return;
                    }
                    match ws.read() {
                        Ok(Message::Text(text)) => {
                            if let Some(ev) = parse_tiktok_bridge_json(text.as_str()) {
                                let _ = event_tx.send(ev);
                            }
                        }
                        Ok(Message::Ping(d)) => {
                            let _ = ws.send(Message::Pong(d));
                        }
                        Ok(Message::Close(_)) => break,
                        Ok(_) => {}
                        Err(tungstenite::Error::Io(ref e))
                            if e.kind() == io::ErrorKind::WouldBlock
                                || e.kind() == io::ErrorKind::TimedOut => {}
                        Err(err) => {
                            if !stop_flag.load(Ordering::Acquire) {
                                set_status(
                                    &status_slot,
                                    &event_tx,
                                    ChatPlatform::TikTok,
                                    PlatformConnectionState::Error(format!(
                                        "TikFinity disconnected ({err})"
                                    )),
                                );
                            }
                            break;
                        }
                    }
                }
            }
            Err(_) => {
                if stop_flag.load(Ordering::Acquire) {
                    return;
                }
                set_status(
                    &status_slot,
                    &event_tx,
                    ChatPlatform::TikTok,
                    PlatformConnectionState::Error(
                        "Waiting for TikFinity on ws://127.0.0.1:21213/".to_owned(),
                    ),
                );
            }
        }

        sleep_interruptible(Duration::from_secs(4), &stop_flag);
    }
}

fn set_ws_read_timeout(stream: &MaybeTlsStream<TcpStream>, timeout: Option<Duration>) {
    match stream {
        MaybeTlsStream::Plain(tcp) => {
            let _ = tcp.set_read_timeout(timeout);
        }
        MaybeTlsStream::NativeTls(tls) => {
            let _ = tls.get_ref().set_read_timeout(timeout);
        }
        _ => {}
    }
}

fn sleep_interruptible(dur: Duration, stop_flag: &AtomicBool) {
    let steps = (dur.as_millis() / 100).max(1);
    for _ in 0..steps {
        if stop_flag.load(Ordering::Acquire) {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_tiktok_relay_url() {
        assert_eq!(
            normalize_tiktok_relay_url("").unwrap(),
            DEFAULT_TIKFINITY_WS_URL
        );
        assert_eq!(
            normalize_tiktok_relay_url("ws://127.0.0.1:21213/").unwrap(),
            "ws://127.0.0.1:21213/"
        );
        assert!(normalize_tiktok_relay_url("http://127.0.0.1:21213/").is_err());
    }

    #[test]
    fn parses_tiktok_bridge_chat_and_gift_json() {
        let chat_json = r#"{"event":"chat","data":{"uniqueId":"nova_tt","nickname":"Nova","comment":"Clean 60fps stream!"}}"#;
        assert_eq!(
            parse_tiktok_bridge_json(chat_json),
            Some(ChatEvent::Message(UnifiedChatMessage {
                platform: ChatPlatform::TikTok,
                author: "Nova".to_owned(),
                author_rgb: DEFAULT_TIKTOK_RGB,
                badges: Vec::new(),
                body: "Clean 60fps stream!".to_owned(),
                emotes: Vec::new(),
            }))
        );

        let gift_json = r#"{"event":"gift","data":{"nickname":"Rex","giftName":"Rose"}}"#;
        assert_eq!(
            parse_tiktok_bridge_json(gift_json),
            Some(ChatEvent::Activity(UnifiedActivityEvent {
                platform: ChatPlatform::TikTok,
                kind: ActivityKind::TikTokGift,
                user: "Rex".to_owned(),
                action: "sent Rose on TikTok".to_owned(),
                age: "now".to_owned(),
            }))
        );
    }
}
