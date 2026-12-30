//! Real-time Kick Live Chat connector using Kick's public v2 channel + messages API
//! (`kick.com/api/v2/channels/{slug}` -> `kick.com/api/v2/channels/{id}/messages`) — zero login needed.
//!
//! Uses Windows' native `WinHttp` HTTP/2 + Schannel networking stack for zero-overhead,
//! clean OS-native HTTPS requests.

use crate::{
    ChatBadge, ChatError, ChatEvent, ChatPlatform, PlatformConnectionState, UnifiedChatMessage,
    set_status,
};
use serde_json::Value;
use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_REFRESH, WINHTTP_FLAG_SECURE,
    WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL, WINHTTP_PROTOCOL_FLAG_HTTP2, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_STATUS_CODE, WinHttpAddRequestHeaders, WinHttpCloseHandle, WinHttpConnect,
    WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable, WinHttpQueryHeaders,
    WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption,
    WinHttpSetTimeouts,
};
use windows::core::{HSTRING, PCWSTR};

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
                emotes: Vec::new(),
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

/// Performs an OS-native HTTPS GET via Windows `WinHttp` (HTTP/2 + Schannel) and returns `(status, body)`.
fn winhttp_get(host: &str, path: &str) -> Result<(u32, String), String> {
    unsafe {
        let ua = HSTRING::from(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        );
        let session = WinHttpOpen(
            PCWSTR(ua.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if session.is_null() {
            return Err("WinHttpOpen failed".to_owned());
        }
        let _ = WinHttpSetTimeouts(session, 6000, 6000, 6000, 8000);
        let h2_flag = WINHTTP_PROTOCOL_FLAG_HTTP2;
        let _ = WinHttpSetOption(
            Some(session),
            WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL,
            Some(std::slice::from_raw_parts(
                (&h2_flag as *const u32).cast::<u8>(),
                std::mem::size_of::<u32>(),
            )),
        );

        let host_w = HSTRING::from(host);
        let conn = WinHttpConnect(session, PCWSTR(host_w.as_ptr()), 443, 0);
        if conn.is_null() {
            let _ = WinHttpCloseHandle(session);
            return Err("WinHttpConnect failed".to_owned());
        }

        let verb = HSTRING::from("GET");
        let path_w = HSTRING::from(path);
        let req = WinHttpOpenRequest(
            conn,
            PCWSTR(verb.as_ptr()),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE | WINHTTP_FLAG_REFRESH,
        );
        if req.is_null() {
            let _ = WinHttpCloseHandle(conn);
            let _ = WinHttpCloseHandle(session);
            return Err("WinHttpOpenRequest failed".to_owned());
        }

        let hdrs: Vec<u16> = "Accept: application/json\r\nAccept-Language: en-US,en;q=0.9\r\n"
            .encode_utf16()
            .collect();
        let _ = WinHttpAddRequestHeaders(req, &hdrs, 0x2000_0000);

        let result = (|| -> Result<(u32, String), String> {
            WinHttpSendRequest(req, None, None, 0, 0, 0)
                .map_err(|e| format!("WinHttpSendRequest: {e}"))?;
            WinHttpReceiveResponse(req, std::ptr::null_mut())
                .map_err(|e| format!("WinHttpReceiveResponse: {e}"))?;

            let mut status_code: u32 = 0;
            let mut status_len = std::mem::size_of::<u32>() as u32;
            WinHttpQueryHeaders(
                req,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some((&mut status_code as *mut u32).cast::<c_void>()),
                &mut status_len,
                std::ptr::null_mut(),
            )
            .map_err(|e| format!("WinHttpQueryHeaders: {e}"))?;

            let mut body = Vec::new();
            loop {
                let mut avail: u32 = 0;
                if WinHttpQueryDataAvailable(req, &mut avail).is_err() || avail == 0 {
                    break;
                }
                let mut chunk = vec![0u8; (avail as usize).min(32_768)];
                let mut read: u32 = 0;
                if WinHttpReadData(req, chunk.as_mut_ptr().cast::<c_void>(), chunk.len() as u32, &mut read)
                    .is_err()
                    || read == 0
                {
                    break;
                }
                body.extend_from_slice(&chunk[..read as usize]);
                if body.len() > 262_144 {
                    break;
                }
            }

            Ok((status_code, String::from_utf8_lossy(&body).into_owned()))
        })();

        let _ = WinHttpCloseHandle(req);
        let _ = WinHttpCloseHandle(conn);
        let _ = WinHttpCloseHandle(session);
        result
    }
}

pub(crate) fn spawn_kick_worker(
    channel: String,
    event_tx: crate::ChatEventSender,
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
    event_tx: crate::ChatEventSender,
    status_slot: Arc<Mutex<PlatformConnectionState>>,
    stop_flag: Arc<AtomicBool>,
) {
    let mut seen_ids: HashSet<String> = HashSet::new();

    while !stop_flag.load(Ordering::Acquire) {
        set_status(
            &status_slot,
            &event_tx,
            ChatPlatform::Kick,
            PlatformConnectionState::Connecting,
        );

        let info_path = format!("/api/v2/channels/{channel}");
        let channel_id = match winhttp_get("kick.com", &info_path) {
            Ok((200, body)) => serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v.get("id").and_then(Value::as_u64)),
            Ok((code, _)) => {
                set_status(
                    &status_slot,
                    &event_tx,
                    ChatPlatform::Kick,
                    PlatformConnectionState::Error(format!(
                        "Kick channel '{channel}' returned HTTP {code}"
                    )),
                );
                None
            }
            Err(err) => {
                set_status(
                    &status_slot,
                    &event_tx,
                    ChatPlatform::Kick,
                    PlatformConnectionState::Error(err),
                );
                None
            }
        };

        let Some(cid) = channel_id else {
            sleep_interruptible(Duration::from_secs(6), &stop_flag);
            continue;
        };

        set_status(
            &status_slot,
            &event_tx,
            ChatPlatform::Kick,
            PlatformConnectionState::Connected(channel.clone()),
        );

        let msgs_path = format!("/api/v2/channels/{cid}/messages");
        let mut first_batch = true;

        loop {
            if stop_flag.load(Ordering::Acquire) {
                return;
            }

            match winhttp_get("kick.com", &msgs_path) {
                Ok((200, body)) => {
                    if let Ok(val) = serde_json::from_str::<Value>(&body) {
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
                Ok((code, _)) => {
                    tracing::warn!(code, "Kick messages poll failed");
                    break;
                }
                Err(err) => {
                    tracing::warn!(%err, "Kick messages WinHttp error");
                    break;
                }
            }

            sleep_interruptible(Duration::from_millis(1200), &stop_flag);
        }

        sleep_interruptible(Duration::from_secs(5), &stop_flag);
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
    use serde_json::json;

    #[test]
    fn normalizes_kick_channels_and_cleans_emotes() {
        assert_eq!(normalize_kick_channel("https://kick.com/xQc").unwrap(), "xqc");
        assert_eq!(
            normalize_kick_channel("@Trainwreckstv").unwrap(),
            "trainwreckstv"
        );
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

    #[test]
    #[ignore]
    fn live_kick_winhttp_returns_200_for_channel_and_messages() {
        let (code, body) = winhttp_get("kick.com", "/api/v2/channels/greekgodx").unwrap();
        println!("Kick greekgodx HTTP status = {code}, len = {}", body.len());
        assert_eq!(code, 200);
        let val: Value = serde_json::from_str(&body).unwrap();
        let cid = val.get("id").and_then(Value::as_u64).expect("channel id");
        let (mcode, mbody) =
            winhttp_get("kick.com", &format!("/api/v2/channels/{cid}/messages")).unwrap();
        println!("Kick messages HTTP status = {mcode}, len = {}", mbody.len());
        assert_eq!(mcode, 200);
    }
}
