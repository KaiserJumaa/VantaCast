//! Lightweight TikTok Live (`@username`) room status & real-time chat/event bridge connector.
//!
//! Supports two modes:
//! 1. **Direct TikTok Live Check:** Probes TikTok Live's public room info over native TLS to detect
//!    whether `@username` is currently live and displays live status in the Creator Rail.
//! 2. **Optional Real-Time WebSocket Relay (e.g. TikFinity / local TikTok-Live-Connector WS):**
//!    When a `ws://` or `wss://` bridge URL is provided in Settings, streams real-time TikTok
//!    comments, gifts, and follows directly into the unified `TT` chat feed with zero emojis.

use crate::{
    ActivityKind, ChatError, ChatEvent, ChatPlatform, PlatformConnectionState,
    UnifiedActivityEvent, UnifiedChatMessage, set_status,
};
use native_tls::TlsConnector;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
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

/// Parses a JSON event line from a TikTok Live WebSocket relay (TikFinity / TikTok-Live-Connector)
/// into a `ChatEvent::Message` or `ChatEvent::Activity` without needing a heavy JSON crate.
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

/// Minimal zero-dependency extractor for simple `"key":"value"` JSON string fields.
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
                run_tiktok_direct_monitor(username, event_tx, status_slot, stop_flag);
            }
        })
        .map_err(|e| ChatError::Connection(e.to_string()))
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

fn run_tiktok_direct_monitor(
    username: String,
    event_tx: Sender<ChatEvent>,
    status_slot: Arc<Mutex<PlatformConnectionState>>,
    stop_flag: Arc<AtomicBool>,
) {
    let mut announced_live = false;

    while !stop_flag.load(Ordering::Acquire) {
        set_status(
            &status_slot,
            &event_tx,
            ChatPlatform::TikTok,
            PlatformConnectionState::Connecting,
        );

        match check_tiktok_room_live(&username) {
            Ok(Some(room_id)) => {
                set_status(
                    &status_slot,
                    &event_tx,
                    ChatPlatform::TikTok,
                    PlatformConnectionState::Connected(format!("@{username} · Live")),
                );
                if !announced_live {
                    announced_live = true;
                    let _ = event_tx.send(ChatEvent::Activity(UnifiedActivityEvent {
                        platform: ChatPlatform::TikTok,
                        kind: ActivityKind::System,
                        user: format!("@{username}"),
                        action: format!("TikTok Live room {room_id} detected"),
                        age: "now".to_owned(),
                    }));
                }
            }
            Ok(None) => {
                announced_live = false;
                set_status(
                    &status_slot,
                    &event_tx,
                    ChatPlatform::TikTok,
                    PlatformConnectionState::Connected(format!("@{username} · Offline")),
                );
            }
            Err(err) => {
                if stop_flag.load(Ordering::Acquire) {
                    return;
                }
                set_status(
                    &status_slot,
                    &event_tx,
                    ChatPlatform::TikTok,
                    PlatformConnectionState::Error(err),
                );
            }
        }

        // Poll room status gently every 15 seconds (0% CPU/GPU impact)
        sleep_interruptible(Duration::from_secs(15), &stop_flag);
    }
}

fn check_tiktok_room_live(username: &str) -> Result<Option<String>, String> {
    let addr = "www.tiktok.com:443"
        .to_socket_addrs()
        .map_err(|e| format!("DNS error: {e}"))?
        .next()
        .ok_or_else(|| "unable to resolve www.tiktok.com".to_owned())?;

    let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| format!("connect error: {e}"))?;
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(5)));

    let connector = TlsConnector::new().map_err(|e| format!("TLS error: {e}"))?;
    let mut tls = connector
        .connect("www.tiktok.com", tcp)
        .map_err(|e| format!("TLS handshake: {e}"))?;

    let req = format!(
        "GET /api-live/user/room/?aid=1988&sourceType=54&uniqueId={username} HTTP/1.1\r\n\
         Host: www.tiktok.com\r\n\
         User-Agent: Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36\r\n\
         Accept: application/json\r\n\
         Connection: close\r\n\r\n"
    );
    tls.write_all(req.as_bytes())
        .map_err(|e| format!("request write: {e}"))?;

    let mut buf = Vec::with_capacity(8192);
    let mut chunk = [0u8; 2048];
    while buf.len() < 32_768 {
        match tls.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
    }

    let text = String::from_utf8_lossy(&buf);
    // TikTok returns `"roomId":"123456..."` and `"status":2` when actively live
    if let Some(room_id) = extract_json_string(&text, "roomId")
        && !room_id.is_empty()
        && room_id != "0"
    {
        return Ok(Some(room_id));
    }
    Ok(None)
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
