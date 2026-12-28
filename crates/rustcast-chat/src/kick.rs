//! Real-time Kick Live Chat connector using Kick's public v2 channel + messages API
//! (`kick.com/api/v2/channels/{slug}` -> `kick.com/api/v2/channels/{id}/messages`) — zero login needed.

use crate::{
    ChatBadge, ChatError, ChatEvent, ChatPlatform, PlatformConnectionState, UnifiedChatMessage,
    set_status,
};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const DEFAULT_KICK_RGB: [u8; 3] = [83, 252, 24];

/// Normalizes a Kick channel slug or URL (`https://kick.com/xqc` -> `xqc`).
pub fn normalize_kick_channel(input: &str) -> Result<String, ChatError> {
    let mut s = input.trim();
    for prefix in [
        "https://www.kick.com/",
        "http://www.kick.com/",
        "https://kick.com/",
        "http://kick.com/",
        "kick.com/",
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
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(ChatError::InvalidTarget(format!(
            "invalid Kick channel name: '{input}'"
        )));
    }
    Ok(clean)
}

/// Parses Kick `/api/v2/channels/{id}/messages` JSON into chronological `(message_id, UnifiedChatMessage)` entries.
pub fn parse_kick_messages_json(val: &Value) -> Vec<(String, UnifiedChatMessage)> {
    let Some(msgs) = val.pointer("/data/messages").and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut out = Vec::with_capacity(msgs.len());
    // Kick returns newest-first; iterate in reverse so chat renders chronologically top-to-bottom.
    for m in msgs.iter().rev() {
        let id = m
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let raw_content = m.get("content").and_then(Value::as_str).unwrap_or("");
        let body = clean_kick_emotes(raw_content);
        if body.is_empty() {
            continue;
        }

        let author = m
            .pointer("/sender/username")
            .and_then(Value::as_str)
            .unwrap_or("Kick Viewer")
            .to_owned();
        let author_rgb = m
            .pointer("/sender/identity/color")
            .and_then(Value::as_str)
            .and_then(parse_hex_rgb)
            .unwrap_or(DEFAULT_KICK_RGB);

        let mut badges = Vec::new();
        if let Some(arr) = m
            .pointer("/sender/identity/badges")
            .and_then(Value::as_array)
        {
            for b in arr {
                let kind = b
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let mapped = match kind.as_str() {
                    "broadcaster" => Some(ChatBadge::Broadcaster),
                    "moderator" => Some(ChatBadge::Moderator),
                    "vip" | "og" => Some(ChatBadge::Vip),
                    "subscriber" => Some(ChatBadge::Subscriber),
                    "founder" => Some(ChatBadge::Founder),
                    _ => None,
                };
                if let Some(cb) = mapped
                    && !badges.contains(&cb)
                {
                    badges.push(cb);
                }
            }
        }

        out.push((
            id,
            UnifiedChatMessage {
                platform: ChatPlatform::Kick,
                author,
                author_rgb,
                badges,
                body,
            },
        ));
    }
    out
}

/// Replaces Kick `[emote:12345:KEKW]` markup with clean `:KEKW:` text.
pub fn clean_kick_emotes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("[emote:") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 7..];
        if let Some(end) = after.find(']') {
            let inner = &after[..end];
            if let Some((_, name)) = inner.split_once(':') {
                out.push(':');
                out.push_str(name);
                out.push(':');
            }
            rest = &after[end + 1..];
        } else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out.trim().to_owned()
}

fn parse_hex_rgb(hex: &str) -> Option<[u8; 3]> {
    let h = hex.strip_prefix('#')?;
    if h.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&h[0..2], 16).ok()?;
    let g = u8::from_str_radix(&h[2..4], 16).ok()?;
    let b = u8::from_str_radix(&h[4..6], 16).ok()?;
    Some([r, g, b])
}

pub(crate) fn spawn_kick_worker(
    channel: String,
    event_tx: Sender<ChatEvent>,
    status_slot: Arc<Mutex<PlatformConnectionState>>,
    stop_flag: Arc<AtomicBool>,
) -> Result<JoinHandle<()>, ChatError> {
    thread::Builder::new()
        .name(format!("rustcast-chat-kk-{channel}"))
        .spawn(move || {
            run_kick_loop(channel, event_tx, status_slot, stop_flag);
        })
        .map_err(|e| ChatError::Connection(e.to_string()))
}

fn run_kick_loop(
    channel: String,
    event_tx: Sender<ChatEvent>,
    status_slot: Arc<Mutex<PlatformConnectionState>>,
    stop_flag: Arc<AtomicBool>,
) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            set_status(
                &status_slot,
                &event_tx,
                ChatPlatform::Kick,
                PlatformConnectionState::Error(format!("runtime error: {e}")),
            );
            return;
        }
    };

    rt.block_on(async move {
        let client = match reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                set_status(
                    &status_slot,
                    &event_tx,
                    ChatPlatform::Kick,
                    PlatformConnectionState::Error(e.to_string()),
                );
                return;
            }
        };

        let mut seen_ids: HashSet<String> = HashSet::new();

        while !stop_flag.load(Ordering::Acquire) {
            set_status(
                &status_slot,
                &event_tx,
                ChatPlatform::Kick,
                PlatformConnectionState::Connecting,
            );

            let info_url = format!("https://kick.com/api/v2/channels/{channel}");
            let channel_id = match client
                .get(&info_url)
                .header("Accept", "application/json")
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => match resp.json::<Value>().await {
                    Ok(v) => v.get("id").and_then(Value::as_u64),
                    Err(_) => None,
                },
                Ok(resp) => {
                    set_status(
                        &status_slot,
                        &event_tx,
                        ChatPlatform::Kick,
                        PlatformConnectionState::Error(format!(
                            "Kick channel '{channel}' returned HTTP {}",
                            resp.status().as_u16()
                        )),
                    );
                    None
                }
                Err(err) => {
                    set_status(
                        &status_slot,
                        &event_tx,
                        ChatPlatform::Kick,
                        PlatformConnectionState::Error(err.to_string()),
                    );
                    None
                }
            };

            let Some(cid) = channel_id else {
                sleep_async_interruptible(Duration::from_secs(6), &stop_flag).await;
                continue;
            };

            set_status(
                &status_slot,
                &event_tx,
                ChatPlatform::Kick,
                PlatformConnectionState::Connected(channel.clone()),
            );

            let msgs_url = format!("https://kick.com/api/v2/channels/{cid}/messages");
            let mut first_batch = true;

            loop {
                if stop_flag.load(Ordering::Acquire) {
                    return;
                }

                match client
                    .get(&msgs_url)
                    .header("Accept", "application/json")
                    .send()
                    .await
                {
                    Ok(resp) if resp.status().is_success() => {
                        if let Ok(val) = resp.json::<Value>().await {
                            let parsed = parse_kick_messages_json(&val);
                            let total = parsed.len();
                            let skip = if first_batch && total > 10 {
                                total - 10
                            } else {
                                0
                            };
                            first_batch = false;

                            for (idx, (id, msg)) in parsed.into_iter().enumerate() {
                                if !id.is_empty() && !seen_ids.insert(id) {
                                    continue;
                                }
                                if idx >= skip {
                                    let _ = event_tx.send(ChatEvent::Message(msg));
                                }
                            }
                            if seen_ids.len() > 800 {
                                seen_ids.clear();
                            }
                        }
                    }
                    Ok(resp) => {
                        tracing::warn!(status = %resp.status(), "Kick messages poll failed");
                        break;
                    }
                    Err(err) => {
                        tracing::warn!(%err, "Kick messages network error");
                        break;
                    }
                }

                sleep_async_interruptible(Duration::from_millis(1200), &stop_flag).await;
            }

            sleep_async_interruptible(Duration::from_secs(5), &stop_flag).await;
        }
    });
}

async fn sleep_async_interruptible(dur: Duration, stop_flag: &AtomicBool) {
    let steps = (dur.as_millis() / 100).max(1);
    for _ in 0..steps {
        if stop_flag.load(Ordering::Acquire) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalizes_kick_channels_and_cleans_emotes() {
        assert_eq!(normalize_kick_channel("https://kick.com/xQc").unwrap(), "xqc");
        assert_eq!(normalize_kick_channel("@Trainwreckstv").unwrap(), "trainwreckstv");
        assert!(normalize_kick_channel("   ").is_err());

        assert_eq!(
            clean_kick_emotes("lets go [emote:37226:KEKW] huge clutch"),
            "lets go :KEKW: huge clutch"
        );
    }

    #[test]
    fn parses_kick_messages_json_chronologically_with_color_and_badges() {
        let sample = json!({
            "data": {
                "messages": [
                    {
                        "id": "msg_2",
                        "content": "second message [emote:123:PogU]",
                        "sender": {
                            "username": "KickMod",
                            "identity": {
                                "color": "#53FC18",
                                "badges": [{ "type": "moderator" }, { "type": "subscriber" }]
                            }
                        }
                    },
                    {
                        "id": "msg_1",
                        "content": "first message",
                        "sender": {
                            "username": "Viewer1",
                            "identity": { "color": "#E4D88F", "badges": [] }
                        }
                    }
                ]
            }
        });

        let parsed = parse_kick_messages_json(&sample);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].0, "msg_1");
        assert_eq!(parsed[0].1.author, "Viewer1");
        assert_eq!(parsed[1].0, "msg_2");
        assert_eq!(parsed[1].1.body, "second message :PogU:");
        assert_eq!(parsed[1].1.author_rgb, [0x53, 0xFC, 0x18]);
        assert_eq!(
            parsed[1].1.badges,
            vec![ChatBadge::Moderator, ChatBadge::Subscriber]
        );
    }
}
