//! Real-time TikTok Live chat, gifts, follows, and subs connector in pure Rust.
//!
//! Powered directly by `piratetok-live-rs` (native TikTok Webcast protobuf WebSocket,
//! zero login / zero external bridge needed), plus optional custom `ws://` bridge support.

use crate::{
    ActivityKind, ChatError, ChatEvent, ChatPlatform, PlatformConnectionState,
    UnifiedActivityEvent, UnifiedChatMessage, set_status,
};
use piratetok_live_rs::TikTokLive;
use piratetok_live_rs::structs::TikTokLiveEvent;
use std::io;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, connect};

const DEFAULT_TIKTOK_RGB: [u8; 3] = [254, 44, 85];

/// Normalizes a TikTok handle or Live URL (`https://www.tiktok.com/@user/live` -> `user`).
pub fn normalize_tiktok_username(input: &str) -> Result<String, ChatError> {
    let mut s = input.trim();
    for prefix in [
        "https://www.tiktok.com/@",
        "http://www.tiktok.com/@",
        "https://tiktok.com/@",
        "http://tiktok.com/@",
        "www.tiktok.com/@",
        "tiktok.com/@",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest;
            break;
        }
    }
    s = s.trim_start_matches('@');
    if let Some(idx) = s.find(['/', '?']) {
        s = &s[..idx];
    }
    let clean = s.to_ascii_lowercase();
    if clean.is_empty()
        || !clean
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
    {
        return Err(ChatError::InvalidTarget(format!(
            "invalid TikTok username: '{input}'"
        )));
    }
    Ok(clean)
}

/// Parses a JSON event line from an optional TikTok Live WebSocket relay (TikFinity / local bridge)
/// into a `ChatEvent::Message` or `ChatEvent::Activity`.
pub fn parse_tiktok_bridge_json(payload: &str) -> Option<ChatEvent> {
    let event_type = extract_json_string(payload, "event")
        .or_else(|| extract_json_string(payload, "type"))
        .unwrap_or_else(|| "chat".to_owned())
        .to_ascii_lowercase();

    let user = extract_json_string(payload, "nickname")
        .or_else(|| extract_json_string(payload, "uniqueId"))
        .or_else(|| extract_json_string(payload, "user"))
        .or_else(|| extract_json_string(payload, "author"))
        .unwrap_or_else(|| "TikTok Viewer".to_owned());

    match event_type.as_str() {
        "chat" | "comment" | "message" => {
            let body = extract_json_string(payload, "comment")
                .or_else(|| extract_json_string(payload, "message"))
                .or_else(|| extract_json_string(payload, "body"))?;
            if body.trim().is_empty() {
                return None;
            }
            Some(ChatEvent::Message(UnifiedChatMessage {
                platform: ChatPlatform::TikTok,
                author: user,
                author_rgb: DEFAULT_TIKTOK_RGB,
                badges: Vec::new(),
                body,
            }))
        }
        "gift" => {
            let gift = extract_json_string(payload, "giftName")
                .or_else(|| extract_json_string(payload, "gift"))
                .unwrap_or_else(|| "a Gift".to_owned());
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

fn extract_json_string(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let start_key = json.find(&needle)?;
    let after_key = &json[start_key + needle.len()..];
    let colon = after_key.find(':')?;
    let after_colon = after_key[colon + 1..].trim_start();
    let content = after_colon.strip_prefix('"')?;

    let mut out = String::new();
    let mut chars = content.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                'n' => out.push(' '),
                'r' => {}
                't' => out.push(' '),
                other => out.push(other),
            },
            other => out.push(other),
        }
    }
    None
}

pub(crate) fn spawn_tiktok_worker(
    username: String,
    bridge_ws_url: Option<String>,
    event_tx: Sender<ChatEvent>,
    status_slot: Arc<Mutex<PlatformConnectionState>>,
    stop_flag: Arc<AtomicBool>,
) -> Result<JoinHandle<()>, ChatError> {
    thread::Builder::new()
        .name(format!("rustcast-chat-tt-{username}"))
        .spawn(move || {
            if let Some(ws_url) = bridge_ws_url {
                run_tiktok_ws_bridge(username, ws_url, event_tx, status_slot, stop_flag);
            } else {
                run_tiktok_native_live(username, event_tx, status_slot, stop_flag);
            }
        })
        .map_err(|e| ChatError::Connection(e.to_string()))
}

fn run_tiktok_native_live(
    username: String,
    event_tx: Sender<ChatEvent>,
    status_slot: Arc<Mutex<PlatformConnectionState>>,
    stop_flag: Arc<AtomicBool>,
) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(err) => {
            set_status(
                &status_slot,
                &event_tx,
                ChatPlatform::TikTok,
                PlatformConnectionState::Error(format!("runtime error: {err}")),
            );
            return;
        }
    };

    rt.block_on(async move {
        while !stop_flag.load(Ordering::Acquire) {
            set_status(
                &status_slot,
                &event_tx,
                ChatPlatform::TikTok,
                PlatformConnectionState::Connecting,
            );

            match TikTokLive::builder(&username).connect().await {
                Ok(mut stream) => {
                    set_status(
                        &status_slot,
                        &event_tx,
                        ChatPlatform::TikTok,
                        PlatformConnectionState::Connected(format!("@{username} · Live")),
                    );

                    loop {
                        if stop_flag.load(Ordering::Acquire) {
                            return;
                        }

                        // Poll with short timeout so Disconnect exits immediately
                        match tokio::time::timeout(
                            Duration::from_millis(250),
                            stream.next_event(),
                        )
                        .await
                        {
                            Ok(Ok(event)) => match event {
                                TikTokLiveEvent::Connected { .. } => {
                                    set_status(
                                        &status_slot,
                                        &event_tx,
                                        ChatPlatform::TikTok,
                                        PlatformConnectionState::Connected(format!(
                                            "@{username} · Live"
                                        )),
                                    );
                                }
                                TikTokLiveEvent::Chat(msg) => {
                                    let body = msg.comment.trim().to_owned();
                                    if !body.is_empty() {
                                        let author = msg
                                            .user
                                            .as_ref()
                                            .map(|u| {
                                                if u.nickname.trim().is_empty() {
                                                    u.unique_id.clone()
                                                } else {
                                                    u.nickname.clone()
                                                }
                                            })
                                            .filter(|s| !s.is_empty())
                                            .unwrap_or_else(|| "TikTok Viewer".to_owned());
                                        let _ = event_tx.send(ChatEvent::Message(
                                            UnifiedChatMessage {
                                                platform: ChatPlatform::TikTok,
                                                author,
                                                author_rgb: DEFAULT_TIKTOK_RGB,
                                                badges: Vec::new(),
                                                body,
                                            },
                                        ));
                                    }
                                }
                                TikTokLiveEvent::Gift(gift) => {
                                    if !gift.is_combo_gift() || gift.is_streak_over() {
                                        let user = gift
                                            .user
                                            .as_ref()
                                            .map(|u| u.nickname.clone())
                                            .filter(|s| !s.is_empty())
                                            .unwrap_or_else(|| "TikTok Viewer".to_owned());
                                        let gift_name = gift
                                            .gift_details
                                            .as_ref()
                                            .map(|d| d.gift_name.clone())
                                            .filter(|s| !s.is_empty())
                                            .unwrap_or_else(|| "a Gift".to_owned());
                                        let count = gift.repeat_count.max(1);
                                        let action = if count > 1 {
                                            format!("sent {gift_name} x{count}")
                                        } else {
                                            format!("sent {gift_name}")
                                        };
                                        let _ = event_tx.send(ChatEvent::Activity(
                                            UnifiedActivityEvent {
                                                platform: ChatPlatform::TikTok,
                                                kind: ActivityKind::TikTokGift,
                                                user,
                                                action,
                                                age: "now".to_owned(),
                                            },
                                        ));
                                    }
                                }
                                TikTokLiveEvent::Follow(social) => {
                                    let user = social
                                        .user
                                        .as_ref()
                                        .map(|u| u.nickname.clone())
                                        .filter(|s| !s.is_empty())
                                        .unwrap_or_else(|| "TikTok Viewer".to_owned());
                                    let _ = event_tx.send(ChatEvent::Activity(
                                        UnifiedActivityEvent {
                                            platform: ChatPlatform::TikTok,
                                            kind: ActivityKind::Follow,
                                            user,
                                            action: "followed on TikTok".to_owned(),
                                            age: "now".to_owned(),
                                        },
                                    ));
                                }
                                TikTokLiveEvent::SubNotify(_)
                                | TikTokLiveEvent::SubscriptionNotify(_) => {
                                    let _ = event_tx.send(ChatEvent::Activity(
                                        UnifiedActivityEvent {
                                            platform: ChatPlatform::TikTok,
                                            kind: ActivityKind::Sub,
                                            user: format!("@{username}"),
                                            action: "New TikTok LIVE Subscriber".to_owned(),
                                            age: "now".to_owned(),
                                        },
                                    ));
                                }
                                TikTokLiveEvent::Disconnected
                                | TikTokLiveEvent::LiveEnded(_) => {
                                    set_status(
                                        &status_slot,
                                        &event_tx,
                                        ChatPlatform::TikTok,
                                        PlatformConnectionState::Error(format!(
                                            "@{username} stream ended"
                                        )),
                                    );
                                    break;
                                }
                                _ => {}
                            },
                            Ok(Err(err)) => {
                                if !stop_flag.load(Ordering::Acquire) {
                                    tracing::warn!(%err, "TikTok live stream error");
                                    set_status(
                                        &status_slot,
                                        &event_tx,
                                        ChatPlatform::TikTok,
                                        PlatformConnectionState::Error(err.to_string()),
                                    );
                                }
                                break;
                            }
                            Err(_) => {
                                // Normal 250ms poll timeout; keep listening
                            }
                        }
                    }
                }
                Err(err) => {
                    if stop_flag.load(Ordering::Acquire) {
                        return;
                    }
                    let msg = err.to_string();
                    tracing::warn!(%msg, "TikTok connect attempt failed");
                    set_status(
                        &status_slot,
                        &event_tx,
                        ChatPlatform::TikTok,
                        PlatformConnectionState::Error(msg),
                    );
                }
            }

            // Wait 8 seconds before retrying cleanly
            for _ in 0..80 {
                if stop_flag.load(Ordering::Acquire) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    });
}

fn run_tiktok_ws_bridge(
    username: String,
    ws_url: String,
    event_tx: Sender<ChatEvent>,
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
                    PlatformConnectionState::Connected(format!("@{username} (WS)")),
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
                                        "bridge retrying: {err}"
                                    )),
                                );
                            }
                            break;
                        }
                    }
                }
            }
            Err(err) => {
                if stop_flag.load(Ordering::Acquire) {
                    return;
                }
                set_status(
                    &status_slot,
                    &event_tx,
                    ChatPlatform::TikTok,
                    PlatformConnectionState::Error(format!("bridge offline: {err}")),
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
    fn normalizes_tiktok_handles_and_live_urls() {
        assert_eq!(normalize_tiktok_username("@Kairo.GG").unwrap(), "kairo.gg");
        assert_eq!(
            normalize_tiktok_username("https://www.tiktok.com/@RustStreamer/live?lang=en").unwrap(),
            "ruststreamer"
        );
        assert!(normalize_tiktok_username("  ").is_err());
        assert!(normalize_tiktok_username("bad handle!").is_err());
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
