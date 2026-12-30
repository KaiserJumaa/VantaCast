//! Pure-Rust Twitch IRC over TLS WebSocket (`wss://irc-ws.chat.twitch.tv:443`).
//!
//! Supports:
//! - Instant read-only connection with zero login (`justinfan<rand>`)
//! - Optional authenticated mode (`username` + `oauth:...`) for sending replies
//! - IRCv3 tags (`display-name`, `color`, `badges`) & `USERNOTICE` subs/raids -> Activity Feed

use crate::{
    ActivityKind, ChatBadge, ChatEmoteSpan, ChatError, ChatEvent, ChatPlatform,
    PlatformConnectionState, UnifiedActivityEvent, UnifiedChatMessage, set_status,
};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, connect};

const TWITCH_IRC_WS_URL: &str = "wss://irc-ws.chat.twitch.tv:443";
const TWITCH_EVENTSUB_WS_URL: &str = "wss://eventsub.wss.twitch.tv/ws";
/// All scopes needed for Twitch Chat reply, Broadcast Title/Game sync, Live EventSub Follows, and Bits.
pub const TWITCH_OAUTH_SCOPES: &str =
    "chat:read+chat:edit+channel:manage:broadcast+moderator:read:followers+bits:read";
const TTG_VANTACAST_TITLE_B64: &str = "VmFudGFDYXN0"; // base64("VantaCast")
const DEFAULT_TWITCH_RGB: [u8; 3] = [169, 112, 255];

/// OAuth token bundle returned by Twitch Token Generator's live 1-click API workflow or refresh endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TwitchOAuthGrant {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub username: Option<String>,
}

/// Progress updates sent from the background 1-click Twitch OAuth flow to the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TwitchAuthFlowUpdate {
    OpenedBrowser { auth_url: String },
    Authorized(TwitchOAuthGrant),
    Failed(String),
}

/// Live connection state of Twitch EventSub `channel.follow` v2 alerts (0% idle CPU/GPU).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TwitchFollowAlertState {
    Inactive,
    NoToken,
    Connecting,
    Ready,
    MissingScope,
    Error(String),
}

/// Parsed Twitch EventSub WebSocket frame action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TwitchEventSubAction {
    Welcome {
        session_id: String,
    },
    Follow {
        message_id: String,
        event: UnifiedActivityEvent,
    },
    Reconnect {
        url: String,
    },
    Keepalive,
    Revoked,
    Ignored,
}

/// Result of parsing one IRC line from Twitch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TwitchParsedLine {
    Ping(String),
    Chat(UnifiedChatMessage),
    ChatAndActivity(UnifiedChatMessage, UnifiedActivityEvent),
    Activity(UnifiedActivityEvent),
    Ignored,
}

/// Normalizes a Twitch channel name or URL (e.g. `https://twitch.tv/Shroud` -> `shroud`).
pub fn normalize_twitch_channel(input: &str) -> Result<String, ChatError> {
    let mut s = input.trim();
    for prefix in [
        "https://www.twitch.tv/",
        "http://www.twitch.tv/",
        "https://twitch.tv/",
        "http://twitch.tv/",
        "twitch.tv/",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest;
            break;
        }
    }
    s = s.trim_start_matches('#').trim_start_matches('@');
    if let Some(idx) = s.find(['/', '?']) {
        s = &s[..idx];
    }
    let clean = s.to_ascii_lowercase();
    if clean.is_empty()
        || !clean
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(ChatError::InvalidTarget(format!(
            "invalid Twitch channel name: '{input}'"
        )));
    }
    Ok(clean)
}

/// Parses one raw Twitch IRCv3 line into a Ping, UnifiedChatMessage, or UnifiedActivityEvent.
pub fn parse_twitch_irc_line(raw_line: &str) -> TwitchParsedLine {
    let line = raw_line.trim_end_matches(['\r', '\n']);
    if line.is_empty() {
        return TwitchParsedLine::Ignored;
    }

    if let Some(rest) = line.strip_prefix("PING ") {
        return TwitchParsedLine::Ping(rest.to_owned());
    }

    let mut tags_str = "";
    let mut rest = line;
    if let Some(after_at) = rest.strip_prefix('@') {
        if let Some((tags, tail)) = after_at.split_once(' ') {
            tags_str = tags;
            rest = tail;
        } else {
            return TwitchParsedLine::Ignored;
        }
    }

    let mut prefix_nick: Option<&str> = None;
    if let Some(after_colon) = rest.strip_prefix(':') {
        if let Some((prefix, tail)) = after_colon.split_once(' ') {
            prefix_nick = prefix.split('!').next();
            rest = tail;
        } else {
            return TwitchParsedLine::Ignored;
        }
    }

    // Parse IRCv3 tags we care about
    let mut display_name = None;
    let mut color_rgb = DEFAULT_TWITCH_RGB;
    let mut badges = Vec::new();
    let mut emotes_raw: Option<&str> = None;
    let mut system_msg = None;
    let mut login = None;
    let mut msg_id = None;
    let mut bits_amount: Option<u32> = None;

    if !tags_str.is_empty() {
        for pair in tags_str.split(';') {
            if let Some((k, v)) = pair.split_once('=') {
                match k {
                    "display-name" if !v.is_empty() => display_name = Some(unescape_irc_tag(v)),
                    "login" if !v.is_empty() => login = Some(v.to_owned()),
                    "msg-id" if !v.is_empty() => msg_id = Some(v),
                    "bits" if !v.is_empty() => bits_amount = v.parse::<u32>().ok(),
                    "emotes" if !v.is_empty() => emotes_raw = Some(v),
                    "color" => {
                        if let Some(rgb) = parse_hex_rgb(v) {
                            color_rgb = rgb;
                        }
                    }
                    "badges" if !v.is_empty() => {
                        for b in v.split(',') {
                            if let Some((name, _)) = b.split_once('/') {
                                let badge = match name {
                                    "broadcaster" => Some(ChatBadge::Broadcaster),
                                    "moderator" => Some(ChatBadge::Moderator),
                                    "vip" => Some(ChatBadge::Vip),
                                    "founder" => Some(ChatBadge::Founder),
                                    "subscriber" => Some(ChatBadge::Subscriber),
                                    "premium" => Some(ChatBadge::Prime),
                                    "bits" | "bits-leader" => Some(ChatBadge::Bits),
                                    _ => None,
                                };
                                if let Some(b) = badge
                                    && !badges.contains(&b)
                                {
                                    badges.push(b);
                                }
                            }
                        }
                    }
                    "system-msg" if !v.is_empty() => system_msg = Some(unescape_irc_tag(v)),
                    _ => {}
                }
            }
        }
    }

    let (cmd, after_cmd) = match rest.split_once(' ') {
        Some(pair) => pair,
        None => return TwitchParsedLine::Ignored,
    };

    match cmd {
        "PRIVMSG" => {
            let body = match after_cmd.split_once(" :") {
                Some((_, msg)) => msg.trim().to_owned(),
                None => return TwitchParsedLine::Ignored,
            };
            if body.is_empty() {
                return TwitchParsedLine::Ignored;
            }
            let author = display_name
                .or_else(|| prefix_nick.map(str::to_owned))
                .unwrap_or_else(|| "Viewer".to_owned());

            // If this PRIVMSG contains Bits (Cheer), ensure the Bits badge is displayed
            if bits_amount.unwrap_or(0) > 0 && !badges.contains(&ChatBadge::Bits) {
                badges.push(ChatBadge::Bits);
            }

            // Handle `/me` action messages cleanly
            let is_action = body.starts_with("\x01ACTION ") && body.ends_with('\x01');
            let clean_body = if is_action {
                let inner = body
                    .strip_prefix("\x01ACTION ")
                    .and_then(|s| s.strip_suffix('\x01'))
                    .unwrap_or(&body);
                format!("* {inner}")
            } else {
                body
            };
            let char_offset = if is_action { 2 } else { 0 };
            let emotes = emotes_raw
                .map(|raw| parse_twitch_emotes_tag(raw, char_offset, clean_body.chars().count()))
                .unwrap_or_default();

            let chat_msg = UnifiedChatMessage {
                platform: ChatPlatform::Twitch,
                author: author.clone(),
                author_rgb: color_rgb,
                badges,
                body: clean_body,
                emotes,
            };

            if let Some(bits) = bits_amount.filter(|&b| b > 0) {
                let alert = UnifiedActivityEvent {
                    platform: ChatPlatform::Twitch,
                    kind: ActivityKind::Bits,
                    user: author,
                    action: format!("cheered {bits} Bits on Twitch"),
                    age: "now".to_owned(),
                };
                TwitchParsedLine::ChatAndActivity(chat_msg, alert)
            } else {
                TwitchParsedLine::Chat(chat_msg)
            }
        }
        "USERNOTICE" => {
            let user = display_name
                .or(login)
                .unwrap_or_else(|| "Twitch Viewer".to_owned());
            let raw_action = system_msg.unwrap_or_else(|| "subscribed on Twitch".to_owned());
            let action = raw_action
                .strip_prefix(&user)
                .map(|rest| rest.trim_start().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or(raw_action);
            let kind = match msg_id.unwrap_or("") {
                "subgift" | "submysterygift" | "anonsubgift" | "giftpaidupgrade" => {
                    ActivityKind::GiftSub
                }
                "raid" => ActivityKind::Raid,
                "bitsbadgetier" => ActivityKind::Bits,
                _ => ActivityKind::Sub,
            };
            TwitchParsedLine::Activity(UnifiedActivityEvent {
                platform: ChatPlatform::Twitch,
                kind,
                user,
                action,
                age: "now".to_owned(),
            })
        }
        _ => TwitchParsedLine::Ignored,
    }
}

fn unescape_irc_tag(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('s') => out.push(' '),
                Some(':') => out.push(';'),
                Some('\\') => out.push('\\'),
                Some('r') => out.push('\r'),
                Some('n') => out.push('\n'),
                Some(other) => out.push(other),
                None => break,
            }
        } else {
            out.push(c);
        }
    }
    out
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

/// Parses Twitch IRCv3 `emotes=` tag (`id:start-end,start2-end2/id2:s-e`) into sorted spans.
pub fn parse_twitch_emotes_tag(
    raw: &str,
    char_offset: usize,
    body_char_len: usize,
) -> Vec<ChatEmoteSpan> {
    let mut out = Vec::new();
    for entry in raw.split('/') {
        let Some((id, positions)) = entry.split_once(':') else {
            continue;
        };
        let id = id.trim();
        if id.is_empty() {
            continue;
        }
        let url = format!("https://static-cdn.jtvnw.net/emoticons/v2/{id}/static/dark/2.0");
        for span in positions.split(',') {
            let Some((s_str, e_str)) = span.split_once('-') else {
                continue;
            };
            let (Ok(s), Ok(e)) = (s_str.parse::<usize>(), e_str.parse::<usize>()) else {
                continue;
            };
            let start_char = s.saturating_add(char_offset);
            let end_char = e.saturating_add(char_offset);
            if start_char <= end_char && end_char < body_char_len {
                out.push(ChatEmoteSpan {
                    start_char,
                    end_char,
                    url: url.clone(),
                });
            }
        }
    }
    out.sort_by_key(|e| e.start_char);
    out
}

fn extract_irc_tag<'a>(raw_line: &'a str, key: &str) -> Option<&'a str> {
    let tags = raw_line.strip_prefix('@')?.split_once(' ')?.0;
    for pair in tags.split(';') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
            && !v.is_empty()
        {
            return Some(v);
        }
    }
    None
}

/// Matches whitespace-separated 7TV/BTTV emote codes in `body` without overlapping existing spans.
pub fn merge_word_emotes(
    body: &str,
    emote_map: &HashMap<String, String>,
    spans: &mut Vec<ChatEmoteSpan>,
) {
    let mut char_idx = 0usize;
    let mut word_start: Option<usize> = None;
    let mut word_buf = String::new();

    let flush = |start: usize,
                 end_excl: usize,
                 word: &str,
                 map: &HashMap<String, String>,
                 spans: &mut Vec<ChatEmoteSpan>| {
        if end_excl <= start {
            return;
        }
        let end_char = end_excl - 1;
        let overlaps = spans
            .iter()
            .any(|s| !(end_char < s.start_char || start > s.end_char));
        if !overlaps && let Some(url) = map.get(word) {
            spans.push(ChatEmoteSpan {
                start_char: start,
                end_char,
                url: url.clone(),
            });
        }
    };

    for ch in body.chars() {
        if ch.is_whitespace() {
            if let Some(st) = word_start.take() {
                flush(st, char_idx, &word_buf, emote_map, spans);
                word_buf.clear();
            }
        } else {
            if word_start.is_none() {
                word_start = Some(char_idx);
            }
            word_buf.push(ch);
        }
        char_idx += 1;
    }
    if let Some(st) = word_start {
        flush(st, char_idx, &word_buf, emote_map, spans);
    }
    spans.sort_by_key(|s| s.start_char);
}

fn load_7tv_emotes_into(room_id: &str, target: &Arc<Mutex<HashMap<String, String>>>) {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    rt.block_on(async {
        let Ok(client) = reqwest::Client::builder()
            .timeout(Duration::from_secs(6))
            .user_agent("VantaCast/0.1")
            .build()
        else {
            return;
        };

        let mut loaded: HashMap<String, String> = HashMap::new();
        let insert_set = |val: &serde_json::Value, out: &mut HashMap<String, String>| {
            let emotes_arr = val
                .get("emotes")
                .or_else(|| val.pointer("/emote_set/emotes"))
                .and_then(serde_json::Value::as_array);
            if let Some(arr) = emotes_arr {
                for e in arr {
                    let name = e.get("name").and_then(serde_json::Value::as_str);
                    let id = e
                        .get("id")
                        .or_else(|| e.pointer("/data/id"))
                        .and_then(serde_json::Value::as_str);
                    if let (Some(n), Some(eid)) = (name, id)
                        && !n.is_empty()
                        && !eid.is_empty()
                    {
                        out.insert(
                            n.to_owned(),
                            format!("https://cdn.7tv.app/emote/{eid}/2x.webp"),
                        );
                    }
                }
            }
        };

        if let Ok(r) = client.get("https://7tv.io/v3/emote-sets/global").send().await
            && r.status().is_success()
            && let Ok(v) = r.json::<serde_json::Value>().await
        {
            insert_set(&v, &mut loaded);
        }
        if let Ok(r) = client
            .get(format!("https://7tv.io/v3/users/twitch/{room_id}"))
            .send()
            .await
            && r.status().is_success()
            && let Ok(v) = r.json::<serde_json::Value>().await
        {
            insert_set(&v, &mut loaded);
        }

        if !loaded.is_empty()
            && let Ok(mut guard) = target.lock()
        {
            guard.extend(loaded);
        }
    });
}

/// Parses one JSON message from Twitch EventSub WebSocket (`wss://eventsub.wss.twitch.tv/ws`).
pub fn parse_twitch_eventsub_message(raw_json: &str) -> TwitchEventSubAction {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw_json) else {
        return TwitchEventSubAction::Ignored;
    };
    let msg_type = val
        .pointer("/metadata/message_type")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    match msg_type {
        "session_welcome" => {
            if let Some(id) = val
                .pointer("/payload/session/id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                TwitchEventSubAction::Welcome {
                    session_id: id.to_owned(),
                }
            } else {
                TwitchEventSubAction::Ignored
            }
        }
        "session_keepalive" => TwitchEventSubAction::Keepalive,
        "session_reconnect" => {
            if let Some(url) = val
                .pointer("/payload/session/reconnect_url")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| s.starts_with("wss://"))
            {
                TwitchEventSubAction::Reconnect {
                    url: url.to_owned(),
                }
            } else {
                TwitchEventSubAction::Ignored
            }
        }
        "revocation" => TwitchEventSubAction::Revoked,
        "notification" => {
            let sub_type = val
                .pointer("/metadata/subscription_type")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if sub_type != "channel.follow" {
                return TwitchEventSubAction::Ignored;
            }
            let message_id = val
                .pointer("/metadata/message_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            let user = val
                .pointer("/payload/event/user_name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    val.pointer("/payload/event/user_login")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or("Twitch Viewer")
                .to_owned();
            TwitchEventSubAction::Follow {
                message_id,
                event: UnifiedActivityEvent {
                    platform: ChatPlatform::Twitch,
                    kind: ActivityKind::Follow,
                    user,
                    action: "just followed on Twitch".to_owned(),
                    age: "now".to_owned(),
                },
            }
        }
        _ => TwitchEventSubAction::Ignored,
    }
}

fn set_follow_state(
    slot: &Arc<Mutex<TwitchFollowAlertState>>,
    state: TwitchFollowAlertState,
) {
    if let Ok(mut g) = slot.lock() {
        *g = state;
    }
}

struct EventSubIdentity {
    client_id: String,
    user_id: String,
    broadcaster_id: String,
    clean_token: String,
}

fn resolve_eventsub_identity(
    oauth_token: &str,
    channel: &str,
) -> Result<EventSubIdentity, TwitchFollowAlertState> {
    let token = strip_twitch_oauth_prefix(oauth_token);
    if token.is_empty() {
        return Err(TwitchFollowAlertState::NoToken);
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| TwitchFollowAlertState::Error(format!("runtime error: {e}")))?;
    rt.block_on(async move {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| TwitchFollowAlertState::Error(format!("http client: {e}")))?;

        let val_resp = client
            .get("https://id.twitch.tv/oauth2/validate")
            .header("Authorization", format!("OAuth {token}"))
            .send()
            .await
            .map_err(|e| TwitchFollowAlertState::Error(format!("validate failed: {e}")))?;
        if val_resp.status().as_u16() == 401 {
            return Err(TwitchFollowAlertState::MissingScope);
        }
        if !val_resp.status().is_success() {
            return Err(TwitchFollowAlertState::Error(format!(
                "validate HTTP {}",
                val_resp.status().as_u16()
            )));
        }
        let val_json: serde_json::Value = val_resp
            .json()
            .await
            .map_err(|e| TwitchFollowAlertState::Error(format!("validate JSON: {e}")))?;

        let client_id = val_json
            .get("client_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| TwitchFollowAlertState::Error("missing client_id".to_owned()))?
            .to_owned();
        let user_id = val_json
            .get("user_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| TwitchFollowAlertState::Error("missing user_id".to_owned()))?
            .to_owned();
        let login = val_json
            .get("login")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        let has_follow_scope = val_json
            .get("scopes")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .any(|s| s.as_str() == Some("moderator:read:followers"))
            })
            .unwrap_or(false);
        if !has_follow_scope {
            return Err(TwitchFollowAlertState::MissingScope);
        }

        let broadcaster_id = if login.eq_ignore_ascii_case(channel) {
            user_id.clone()
        } else {
            let user_resp = client
                .get("https://api.twitch.tv/helix/users")
                .query(&[("login", channel)])
                .header("Client-Id", &client_id)
                .header("Authorization", format!("Bearer {token}"))
                .send()
                .await
                .map_err(|e| TwitchFollowAlertState::Error(format!("lookup channel: {e}")))?;
            if !user_resp.status().is_success() {
                return Err(TwitchFollowAlertState::Error(format!(
                    "lookup channel HTTP {}",
                    user_resp.status().as_u16()
                )));
            }
            let uj: serde_json::Value = user_resp
                .json()
                .await
                .map_err(|e| TwitchFollowAlertState::Error(format!("users JSON: {e}")))?;
            uj.pointer("/data/0/id")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
                .unwrap_or_else(|| user_id.clone())
        };

        Ok(EventSubIdentity {
            client_id,
            user_id,
            broadcaster_id,
            clean_token: token,
        })
    })
}

fn subscribe_eventsub_follow(
    ident: &EventSubIdentity,
    session_id: &str,
) -> Result<(), TwitchFollowAlertState> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| TwitchFollowAlertState::Error(format!("runtime error: {e}")))?;
    rt.block_on(async move {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| TwitchFollowAlertState::Error(format!("http client: {e}")))?;

        let body = serde_json::json!({
            "type": "channel.follow",
            "version": "2",
            "condition": {
                "broadcaster_user_id": ident.broadcaster_id,
                "moderator_user_id": ident.user_id
            },
            "transport": {
                "method": "websocket",
                "session_id": session_id
            }
        });

        let resp = client
            .post("https://api.twitch.tv/helix/eventsub/subscriptions")
            .header("Client-Id", &ident.client_id)
            .header("Authorization", format!("Bearer {}", ident.clean_token))
            .json(&body)
            .send()
            .await
            .map_err(|e| TwitchFollowAlertState::Error(format!("EventSub subscribe failed: {e}")))?;

        let code = resp.status().as_u16();
        if resp.status().is_success() {
            Ok(())
        } else if code == 401 || code == 403 {
            Err(TwitchFollowAlertState::MissingScope)
        } else {
            let txt = resp.text().await.unwrap_or_default();
            Err(TwitchFollowAlertState::Error(format!(
                "EventSub HTTP {code}: {txt}"
            )))
        }
    })
}

fn run_twitch_eventsub_loop(
    channel: String,
    oauth_token: String,
    event_tx: crate::ChatEventSender,
    follow_state: Arc<Mutex<TwitchFollowAlertState>>,
    stop_flag: Arc<AtomicBool>,
) {
    set_follow_state(&follow_state, TwitchFollowAlertState::Connecting);

    let ident = loop {
        if stop_flag.load(Ordering::Acquire) {
            return;
        }
        match resolve_eventsub_identity(&oauth_token, &channel) {
            Ok(id) => break id,
            Err(TwitchFollowAlertState::MissingScope) => {
                set_follow_state(&follow_state, TwitchFollowAlertState::MissingScope);
                return;
            }
            Err(TwitchFollowAlertState::NoToken) => {
                set_follow_state(&follow_state, TwitchFollowAlertState::NoToken);
                return;
            }
            Err(other) => {
                set_follow_state(&follow_state, other);
                sleep_interruptible(Duration::from_secs(15), &stop_flag);
            }
        }
    };

    let mut next_url = TWITCH_EVENTSUB_WS_URL.to_owned();
    let mut is_reconnect = false;
    let mut seen_ids: VecDeque<String> = VecDeque::with_capacity(64);

    while !stop_flag.load(Ordering::Acquire) {
        match connect(next_url.as_str()) {
            Ok((mut ws, _)) => {
                set_ws_read_timeout(ws.get_ref(), Some(Duration::from_millis(200)));
                let mut requested_reconnect: Option<String> = None;

                loop {
                    if stop_flag.load(Ordering::Acquire) {
                        let _ = ws.close(None);
                        return;
                    }
                    match ws.read() {
                        Ok(Message::Text(txt)) => {
                            match parse_twitch_eventsub_message(txt.as_str()) {
                                TwitchEventSubAction::Welcome { session_id } => {
                                    if is_reconnect {
                                        set_follow_state(&follow_state, TwitchFollowAlertState::Ready);
                                    } else {
                                        match subscribe_eventsub_follow(&ident, &session_id) {
                                            Ok(()) => {
                                                set_follow_state(
                                                    &follow_state,
                                                    TwitchFollowAlertState::Ready,
                                                );
                                            }
                                            Err(TwitchFollowAlertState::MissingScope) => {
                                                set_follow_state(
                                                    &follow_state,
                                                    TwitchFollowAlertState::MissingScope,
                                                );
                                                let _ = ws.close(None);
                                                return;
                                            }
                                            Err(err_state) => {
                                                set_follow_state(&follow_state, err_state);
                                                let _ = ws.close(None);
                                                break;
                                            }
                                        }
                                    }
                                }
                                TwitchEventSubAction::Follow { message_id, event } => {
                                    let is_dup = !message_id.is_empty()
                                        && seen_ids.iter().any(|id| id == &message_id);
                                    if !is_dup {
                                        if !message_id.is_empty() {
                                            if seen_ids.len() >= 64 {
                                                seen_ids.pop_front();
                                            }
                                            seen_ids.push_back(message_id);
                                        }
                                        let _ = event_tx.send(ChatEvent::Activity(event));
                                    }
                                }
                                TwitchEventSubAction::Reconnect { url } => {
                                    requested_reconnect = Some(url);
                                    let _ = ws.close(None);
                                    break;
                                }
                                TwitchEventSubAction::Revoked => {
                                    set_follow_state(
                                        &follow_state,
                                        TwitchFollowAlertState::MissingScope,
                                    );
                                    let _ = ws.close(None);
                                    return;
                                }
                                TwitchEventSubAction::Keepalive | TwitchEventSubAction::Ignored => {}
                            }
                        }
                        Ok(Message::Ping(data)) => {
                            let _ = ws.send(Message::Pong(data));
                        }
                        Ok(Message::Close(_)) => break,
                        Ok(_) => {}
                        Err(tungstenite::Error::Io(ref e))
                            if e.kind() == io::ErrorKind::WouldBlock
                                || e.kind() == io::ErrorKind::TimedOut => {}
                        Err(err) => {
                            if !stop_flag.load(Ordering::Acquire) {
                                tracing::warn!(%err, "Twitch EventSub read error, reconnecting");
                            }
                            break;
                        }
                    }
                }

                if let Some(url) = requested_reconnect {
                    next_url = url;
                    is_reconnect = true;
                    continue;
                }
            }
            Err(err) => {
                if stop_flag.load(Ordering::Acquire) {
                    return;
                }
                tracing::warn!(%err, "Twitch EventSub connect failed");
                set_follow_state(
                    &follow_state,
                    TwitchFollowAlertState::Error(err.to_string()),
                );
            }
        }

        next_url = TWITCH_EVENTSUB_WS_URL.to_owned();
        is_reconnect = false;
        sleep_interruptible(Duration::from_secs(8), &stop_flag);
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_twitch_worker(
    channel: String,
    username: Option<String>,
    oauth_token: Option<String>,
    event_tx: crate::ChatEventSender,
    status_slot: Arc<Mutex<PlatformConnectionState>>,
    follow_state: Arc<Mutex<TwitchFollowAlertState>>,
    outbound_rx: Receiver<String>,
    stop_flag: Arc<AtomicBool>,
) -> Result<JoinHandle<()>, ChatError> {
    if let Some(tok) = oauth_token.clone() {
        let es_channel = channel.clone();
        let es_tx = event_tx.clone();
        let es_state = Arc::clone(&follow_state);
        let es_stop = Arc::clone(&stop_flag);
        let _ = thread::Builder::new()
            .name(format!("rustcast-tw-eventsub-{es_channel}"))
            .spawn(move || {
                run_twitch_eventsub_loop(es_channel, tok, es_tx, es_state, es_stop);
            });
    } else {
        set_follow_state(&follow_state, TwitchFollowAlertState::NoToken);
    }

    thread::Builder::new()
        .name(format!("rustcast-chat-tw-{channel}"))
        .spawn(move || {
            run_twitch_loop(
                channel,
                username,
                oauth_token,
                event_tx,
                status_slot,
                outbound_rx,
                stop_flag,
            );
        })
        .map_err(|e| ChatError::Connection(e.to_string()))
}

fn run_twitch_loop(
    channel: String,
    username: Option<String>,
    oauth_token: Option<String>,
    event_tx: crate::ChatEventSender,
    status_slot: Arc<Mutex<PlatformConnectionState>>,
    outbound_rx: Receiver<String>,
    stop_flag: Arc<AtomicBool>,
) {
    while !stop_flag.load(Ordering::Acquire) {
        set_status(
            &status_slot,
            &event_tx,
            ChatPlatform::Twitch,
            PlatformConnectionState::Connecting,
        );

        match connect(TWITCH_IRC_WS_URL) {
            Ok((mut ws, _resp)) => {
                // Set short read timeout so stop_flag and outbound messages are responsive
                set_ws_read_timeout(ws.get_ref(), Some(Duration::from_millis(120)));

                let (pass, nick) = match (&oauth_token, &username) {
                    (Some(tok), Some(u)) => (tok.clone(), u.clone()),
                    _ => {
                        let seed = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.subsec_nanos() % 89_999 + 10_000)
                            .unwrap_or(42_420);
                        ("SCHMOOPIIE".to_owned(), format!("justinfan{seed}"))
                    }
                };

                let init_cmds = [
                    "CAP REQ :twitch.tv/tags twitch.tv/commands".to_owned(),
                    format!("PASS {pass}"),
                    format!("NICK {nick}"),
                    format!("JOIN #{channel}"),
                ];

                let mut init_ok = true;
                for cmd in init_cmds {
                    if ws.send(Message::Text(cmd.into())).is_err() {
                        init_ok = false;
                        break;
                    }
                }
                if !init_ok {
                    set_status(
                        &status_slot,
                        &event_tx,
                        ChatPlatform::Twitch,
                        PlatformConnectionState::Error("IRC login write failed".to_owned()),
                    );
                    sleep_interruptible(Duration::from_secs(3), &stop_flag);
                    continue;
                }

                let mode_tag = if oauth_token.is_some() && username.is_some() {
                    format!("#{channel}")
                } else {
                    format!("#{channel} (read-only)")
                };
                set_status(
                    &status_slot,
                    &event_tx,
                    ChatPlatform::Twitch,
                    PlatformConnectionState::Connected(mode_tag),
                );

                // 7TV global + channel emote lookup (fetched once on room-id detection, 0% idle cost)
                let third_party_emotes: Arc<Mutex<HashMap<String, String>>> =
                    Arc::new(Mutex::new(HashMap::new()));
                let mut fetched_7tv_room: Option<String> = None;

                loop {
                    if stop_flag.load(Ordering::Acquire) {
                        let _ = ws.close(None);
                        return;
                    }

                    // Send any queued user replies
                    while let Ok(msg) = outbound_rx.try_recv() {
                        let wire = format!("PRIVMSG #{channel} :{msg}");
                        if ws.send(Message::Text(wire.into())).is_err() {
                            break;
                        }
                    }

                    match ws.read() {
                        Ok(Message::Text(text)) => {
                            for line in text.as_str().lines() {
                                if fetched_7tv_room.is_none()
                                    && let Some(room_id) = extract_irc_tag(line, "room-id")
                                {
                                    fetched_7tv_room = Some(room_id.to_owned());
                                    let map_bg = Arc::clone(&third_party_emotes);
                                    let rid = room_id.to_owned();
                                    let _ = thread::Builder::new()
                                        .name("rustcast-7tv-emotes".to_owned())
                                        .spawn(move || {
                                            load_7tv_emotes_into(&rid, &map_bg);
                                        });
                                }
                                match parse_twitch_irc_line(line) {
                                    TwitchParsedLine::Ping(payload) => {
                                        let _ = ws.send(Message::Text(
                                            format!("PONG {payload}").into(),
                                        ));
                                    }
                                    TwitchParsedLine::Chat(mut msg) => {
                                        if let Ok(map) = third_party_emotes.lock()
                                            && !map.is_empty()
                                        {
                                            merge_word_emotes(&msg.body, &map, &mut msg.emotes);
                                        }
                                        let _ = event_tx.send(ChatEvent::Message(msg));
                                    }
                                    TwitchParsedLine::ChatAndActivity(mut msg, act) => {
                                        if let Ok(map) = third_party_emotes.lock()
                                            && !map.is_empty()
                                        {
                                            merge_word_emotes(&msg.body, &map, &mut msg.emotes);
                                        }
                                        let _ = event_tx.send(ChatEvent::Message(msg));
                                        let _ = event_tx.send(ChatEvent::Activity(act));
                                    }
                                    TwitchParsedLine::Activity(act) => {
                                        let _ = event_tx.send(ChatEvent::Activity(act));
                                    }
                                    TwitchParsedLine::Ignored => {}
                                }
                            }
                        }
                        Ok(Message::Ping(data)) => {
                            let _ = ws.send(Message::Pong(data));
                        }
                        Ok(Message::Close(_)) => break,
                        Ok(_) => {}
                        Err(tungstenite::Error::Io(ref e))
                            if e.kind() == io::ErrorKind::WouldBlock
                                || e.kind() == io::ErrorKind::TimedOut => {}
                        Err(err) => {
                            if !stop_flag.load(Ordering::Acquire) {
                                tracing::warn!(%err, "Twitch chat read error, reconnecting");
                                set_status(
                                    &status_slot,
                                    &event_tx,
                                    ChatPlatform::Twitch,
                                    PlatformConnectionState::Error(format!(
                                        "reconnecting: {err}"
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
                tracing::warn!(%err, "Twitch chat connect failed");
                set_status(
                    &status_slot,
                    &event_tx,
                    ChatPlatform::Twitch,
                    PlatformConnectionState::Error(err.to_string()),
                );
            }
        }

        sleep_interruptible(Duration::from_secs(3), &stop_flag);
    }
}

fn set_ws_read_timeout(stream: &MaybeTlsStream<std::net::TcpStream>, timeout: Option<Duration>) {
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

/// Desired Twitch channel metadata to push via Twitch Helix API (`PATCH /helix/channels`).
#[derive(Debug, Clone)]
pub struct TwitchBroadcastUpdate {
    pub title: String,
    pub category: String,
    pub tags: Vec<String>,
    pub language: String,
}

/// Successful response from syncing Twitch broadcast title & game category.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TwitchSyncResult {
    pub channel_login: String,
    pub resolved_game: Option<String>,
}

/// Strips optional `oauth:` or `Bearer ` prefix from a pasted Twitch token.
pub fn strip_twitch_oauth_prefix(raw: &str) -> String {
    let t = raw.trim();
    t.strip_prefix("oauth:")
        .or_else(|| t.strip_prefix("Bearer "))
        .or_else(|| t.strip_prefix("OAuth "))
        .unwrap_or(t)
        .trim()
        .to_owned()
}

/// Maps UI language label to Twitch Helix ISO-639-1 2-letter language code.
pub fn language_to_iso_code(lang: &str) -> Option<&'static str> {
    match lang.trim().to_ascii_lowercase().as_str() {
        "english" | "en" => Some("en"),
        "spanish" | "es" => Some("es"),
        "french" | "fr" => Some("fr"),
        "german" | "de" => Some("de"),
        "portuguese" | "pt" => Some("pt"),
        "arabic" | "ar" => Some("ar"),
        "japanese" | "ja" => Some("ja"),
        _ => None,
    }
}

/// Sanitizes comma-separated tags for Twitch Helix (max 10 tags, alphanumeric only, <= 25 chars each).
pub fn sanitize_twitch_tags(raw_tags: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for tag in raw_tags {
        let cleaned: String = tag
            .chars()
            .filter(|c| c.is_alphanumeric())
            .take(25)
            .collect();
        if !cleaned.is_empty()
            && !out
                .iter()
                .any(|existing: &String| existing.eq_ignore_ascii_case(&cleaned))
        {
            out.push(cleaned);
            if out.len() >= 10 {
                break;
            }
        }
    }
    out
}

/// Parses one JSON response from `https://twitchtokengenerator.com/api/status/{id}` or `/api/refresh/{refresh}`.
/// - `Ok(Some(grant))` => user authorized and credentials arrived
/// - `Ok(None)` => still waiting for the user to click Authorize in browser (`error == 3`)
/// - `Err(msg)` => expired or failed
pub fn parse_ttg_status_json(raw: &str) -> Result<Option<TwitchOAuthGrant>, String> {
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("parse auth JSON: {e}"))?;
    let success = val
        .get("success")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !success {
        let err_code = val.get("error").and_then(|v| v.as_u64()).unwrap_or(0);
        if err_code == 3 {
            return Ok(None);
        }
        let msg = val
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("Twitch authorization did not complete");
        return Err(msg.to_owned());
    }

    let access_token = val
        .get("token")
        .or_else(|| val.get("access_token"))
        .and_then(|v| v.as_str())
        .map(strip_twitch_oauth_prefix)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Twitch auth response missing access token".to_owned())?;
    let refresh_token = val
        .get("refresh")
        .or_else(|| val.get("refresh_token"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let username = val
        .get("username")
        .or_else(|| val.get("login"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    Ok(Some(TwitchOAuthGrant {
        access_token,
        refresh_token,
        username,
    }))
}

/// Runs a fresh single-use 1-click Twitch OAuth flow:
/// 1. Creates a brand-new workflow on `twitchtokengenerator.com/api/create/...` (never stale/expired!)
/// 2. Sends `OpenedBrowser { auth_url }` so the UI opens it immediately
/// 3. Polls `/api/status/{id}` every 2s until the user clicks Authorize, then delivers `Authorized(grant)`
///    with zero copy-pasting required!
pub fn run_twitch_oauth_flow(
    tx: std::sync::mpsc::Sender<TwitchAuthFlowUpdate>,
    cancel: Arc<AtomicBool>,
) {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        let _ = tx.send(TwitchAuthFlowUpdate::Failed(
            "Failed to initialize HTTP runtime".to_owned(),
        ));
        return;
    };

    rt.block_on(async move {
        let Ok(client) = reqwest::Client::builder()
            .timeout(Duration::from_secs(12))
            .user_agent("VantaCast/0.1")
            .build()
        else {
            let _ = tx.send(TwitchAuthFlowUpdate::Failed(
                "Failed to create HTTP client".to_owned(),
            ));
            return;
        };

        let create_url = format!(
            "https://twitchtokengenerator.com/api/create/{TTG_VANTACAST_TITLE_B64}/{TWITCH_OAUTH_SCOPES}"
        );
        let create_resp = match client.get(&create_url).send().await {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                let _ = tx.send(TwitchAuthFlowUpdate::Failed(format!(
                    "Twitch auth service returned HTTP {}",
                    r.status().as_u16()
                )));
                return;
            }
            Err(e) => {
                let _ = tx.send(TwitchAuthFlowUpdate::Failed(format!(
                    "Could not reach Twitch auth service: {e}"
                )));
                return;
            }
        };

        let create_json: serde_json::Value = match create_resp.json().await {
            Ok(v) => v,
            Err(e) => {
                let _ = tx.send(TwitchAuthFlowUpdate::Failed(format!(
                    "Invalid Twitch auth response: {e}"
                )));
                return;
            }
        };
        let Some(flow_id) = create_json
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            let _ = tx.send(TwitchAuthFlowUpdate::Failed(
                "Twitch auth service did not return a workflow ID".to_owned(),
            ));
            return;
        };
        let auth_url = create_json
            .get("message")
            .and_then(|v| v.as_str())
            .filter(|s| s.starts_with("https://"))
            .map(str::to_owned)
            .unwrap_or_else(|| format!("https://twitchtokengenerator.com/api/{flow_id}"));

        if tx
            .send(TwitchAuthFlowUpdate::OpenedBrowser { auth_url })
            .is_err()
        {
            return;
        }

        let status_url = format!("https://twitchtokengenerator.com/api/status/{flow_id}");
        // Poll every 2s for up to 3 minutes while user clicks Authorize in browser
        for _ in 0..90 {
            for _ in 0..10 {
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            if cancel.load(Ordering::Acquire) {
                return;
            }

            let Ok(resp) = client.get(&status_url).send().await else {
                continue;
            };
            let Ok(body) = resp.text().await else {
                continue;
            };
            match parse_ttg_status_json(&body) {
                Ok(Some(mut grant)) => {
                    if grant.username.is_none()
                        && let Ok(val_resp) = client
                            .get("https://id.twitch.tv/oauth2/validate")
                            .header("Authorization", format!("OAuth {}", grant.access_token))
                            .send()
                            .await
                        && val_resp.status().is_success()
                        && let Ok(vj) = val_resp.json::<serde_json::Value>().await
                    {
                        grant.username = vj
                            .get("login")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                    }
                    let _ = tx.send(TwitchAuthFlowUpdate::Authorized(grant));
                    return;
                }
                Ok(None) => continue, // error 3: still waiting for user click
                Err(msg) => {
                    let _ = tx.send(TwitchAuthFlowUpdate::Failed(msg));
                    return;
                }
            }
        }

        let _ = tx.send(TwitchAuthFlowUpdate::Failed(
            "Twitch auth timed out — click Get Twitch Auth to try again".to_owned(),
        ));
    });
}

/// Silently renews an expired Twitch Access Token using the locally stored refresh token.
pub fn refresh_twitch_oauth_token(refresh_token: &str) -> Result<TwitchOAuthGrant, String> {
    let rt_clean = refresh_token.trim();
    if rt_clean.is_empty() {
        return Err("Refresh token is empty".to_owned());
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("async runtime error: {e}"))?;
    rt.block_on(async move {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .user_agent("VantaCast/0.1")
            .build()
            .map_err(|e| format!("http client error: {e}"))?;
        let url = format!("https://twitchtokengenerator.com/api/refresh/{rt_clean}");
        let resp = client
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("Twitch refresh request failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("Twitch refresh HTTP {}", resp.status().as_u16()));
        }
        let body = resp
            .text()
            .await
            .map_err(|e| format!("read refresh body: {e}"))?;
        let mut grant = parse_ttg_status_json(&body)?
            .ok_or_else(|| "Twitch refresh returned pending status".to_owned())?;
        if grant.refresh_token.is_none() {
            grant.refresh_token = Some(rt_clean.to_owned());
        }
        Ok(grant)
    })
}

/// Resolves the Twitch channel `login` username from an OAuth token via `GET /oauth2/validate`.
/// Lets VantaCast automatically fill & connect the user's Twitch chat when they paste an auth token.
pub fn resolve_twitch_login_from_token(oauth_token: &str) -> Result<String, String> {
    let token = strip_twitch_oauth_prefix(oauth_token);
    if token.is_empty() {
        return Err("Twitch OAuth token is empty".to_owned());
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("async runtime error: {e}"))?;
    rt.block_on(async move {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .build()
            .map_err(|e| format!("http client error: {e}"))?;
        let resp = client
            .get("https://id.twitch.tv/oauth2/validate")
            .header("Authorization", format!("OAuth {token}"))
            .send()
            .await
            .map_err(|e| format!("Twitch validate failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!(
                "Twitch token invalid or expired (HTTP {})",
                resp.status().as_u16()
            ));
        }
        let json: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("parse Twitch validate JSON: {e}"))?;
        let login = json
            .get("login")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Twitch validate response missing login".to_owned())?;
        Ok(login.to_owned())
    })
}

/// Pushes Stream Title, Game/Category, Language, and Tags directly to the user's Twitch channel
/// using Twitch's official Helix API (`/oauth2/validate` -> `/helix/games` -> `PATCH /helix/channels`).
pub fn sync_twitch_broadcast_info(
    oauth_token: &str,
    update: &TwitchBroadcastUpdate,
) -> Result<TwitchSyncResult, String> {
    let token = strip_twitch_oauth_prefix(oauth_token);
    if token.is_empty() {
        return Err(
            "Paste a Twitch Auth Token (with channel:manage:broadcast) to auto-update Twitch title & game."
                .to_owned(),
        );
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("async runtime error: {e}"))?;

    rt.block_on(async move {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| format!("http client error: {e}"))?;

        let val_resp = client
            .get("https://id.twitch.tv/oauth2/validate")
            .header("Authorization", format!("OAuth {token}"))
            .send()
            .await
            .map_err(|e| format!("Twitch validate failed: {e}"))?;

        if !val_resp.status().is_success() {
            return Err(format!(
                "Twitch auth token invalid or expired (HTTP {}). Click 'Get Twitch Auth' to generate a fresh token.",
                val_resp.status().as_u16()
            ));
        }

        let val_json: serde_json::Value = val_resp
            .json()
            .await
            .map_err(|e| format!("parse Twitch validate JSON: {e}"))?;

        let client_id = val_json
            .get("client_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Twitch validate missing client_id".to_owned())?
            .to_owned();
        let user_id = val_json
            .get("user_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Twitch validate missing user_id".to_owned())?
            .to_owned();
        let login = val_json
            .get("login")
            .and_then(|v| v.as_str())
            .unwrap_or("your channel")
            .to_owned();

        let has_scope = val_json
            .get("scopes")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .any(|s| s.as_str() == Some("channel:manage:broadcast"))
            })
            .unwrap_or(false);
        if !has_scope {
            return Err(
                "Token needs 'channel:manage:broadcast'. On twitchtokengenerator.com, pick Custom Scope Token, check 'channel:manage:broadcast', then click Paste Token."
                    .to_owned(),
            );
        }

        let mut game_id: Option<String> = None;
        let mut resolved_game: Option<String> = None;
        let cat = update.category.trim();
        if !cat.is_empty() {
            if let Ok(resp) = client
                .get("https://api.twitch.tv/helix/games")
                .query(&[("name", cat)])
                .header("Client-Id", &client_id)
                .header("Authorization", format!("Bearer {token}"))
                .send()
                .await
                && resp.status().is_success()
                && let Ok(j) = resp.json::<serde_json::Value>().await
                && let Some(first) = j.get("data").and_then(|d| d.as_array()).and_then(|a| a.first())
            {
                game_id = first.get("id").and_then(|v| v.as_str()).map(str::to_owned);
                resolved_game = first.get("name").and_then(|v| v.as_str()).map(str::to_owned);
            }

            if game_id.is_none()
                && let Ok(resp) = client
                    .get("https://api.twitch.tv/helix/search/categories")
                    .query(&[("query", cat), ("first", "1")])
                    .header("Client-Id", &client_id)
                    .header("Authorization", format!("Bearer {token}"))
                    .send()
                    .await
                && resp.status().is_success()
                && let Ok(j) = resp.json::<serde_json::Value>().await
                && let Some(first) = j.get("data").and_then(|d| d.as_array()).and_then(|a| a.first())
            {
                game_id = first.get("id").and_then(|v| v.as_str()).map(str::to_owned);
                resolved_game = first.get("name").and_then(|v| v.as_str()).map(str::to_owned);
            }
        }

        let mut body = serde_json::Map::new();
        let title_clean = update.title.trim();
        if !title_clean.is_empty() {
            body.insert(
                "title".to_owned(),
                serde_json::Value::String(title_clean.chars().take(140).collect()),
            );
        }
        if let Some(gid) = &game_id {
            body.insert("game_id".to_owned(), serde_json::Value::String(gid.clone()));
        }
        if let Some(iso) = language_to_iso_code(&update.language) {
            body.insert(
                "broadcaster_language".to_owned(),
                serde_json::Value::String(iso.to_owned()),
            );
        }
        let tags = sanitize_twitch_tags(&update.tags);
        if !tags.is_empty() {
            body.insert(
                "tags".to_owned(),
                serde_json::Value::Array(tags.into_iter().map(serde_json::Value::String).collect()),
            );
        }

        let patch_resp = client
            .patch("https://api.twitch.tv/helix/channels")
            .query(&[("broadcaster_id", user_id.as_str())])
            .header("Client-Id", &client_id)
            .header("Authorization", format!("Bearer {token}"))
            .json(&serde_json::Value::Object(body))
            .send()
            .await
            .map_err(|e| format!("Twitch channel update failed: {e}"))?;

        if !patch_resp.status().is_success() {
            let status = patch_resp.status().as_u16();
            let err_txt = patch_resp.text().await.unwrap_or_default();
            return Err(format!("Twitch rejected update (HTTP {status}): {err_txt}"));
        }

        Ok(TwitchSyncResult {
            channel_login: login,
            resolved_game,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_twitch_channel_names_and_urls() {
        assert_eq!(normalize_twitch_channel("Shroud").unwrap(), "shroud");
        assert_eq!(normalize_twitch_channel("#tarik").unwrap(), "tarik");
        assert_eq!(
            normalize_twitch_channel("https://www.twitch.tv/Caedrel?referrer=raid").unwrap(),
            "caedrel"
        );
        assert!(normalize_twitch_channel("   ").is_err());
        assert!(normalize_twitch_channel("bad!name").is_err());
    }

    #[test]
    fn parses_twitch_ircv3_privmsg_with_badges_and_color() {
        let line = "@badge-info=;badges=moderator/1,subscriber/12;color=#1E90FF;display-name=NightMod :nightmod!nightmod@nightmod.tmi.twitch.tv PRIVMSG #rustcast :Zero input delay feels insane!\r\n";
        let parsed = parse_twitch_irc_line(line);
        assert_eq!(
            parsed,
            TwitchParsedLine::Chat(UnifiedChatMessage {
                platform: ChatPlatform::Twitch,
                author: "NightMod".to_owned(),
                author_rgb: [0x1E, 0x90, 0xFF],
                badges: vec![ChatBadge::Moderator, ChatBadge::Subscriber],
                body: "Zero input delay feels insane!".to_owned(),
                emotes: Vec::new(),
            })
        );
    }

    #[test]
    fn parses_twitch_ircv3_emotes_tag_and_merges_7tv_without_overlap() {
        let line = "@color=#FF4500;display-name=helmutt__;emotes=425618:0-2,4-6 :helmutt__!h@h.tmi.twitch.tv PRIVMSG #kkaiserr1 :LUL LUL KEKW\r\n";
        let TwitchParsedLine::Chat(mut msg) = parse_twitch_irc_line(line) else {
            panic!("expected chat message");
        };
        assert_eq!(msg.emotes.len(), 2);
        assert_eq!((msg.emotes[0].start_char, msg.emotes[0].end_char), (0, 2));
        assert_eq!((msg.emotes[1].start_char, msg.emotes[1].end_char), (4, 6));
        assert!(msg.emotes[0].url.contains("425618"));

        let mut map = HashMap::new();
        map.insert("KEKW".to_owned(), "https://cdn.7tv.app/emote/abc/2x.webp".to_owned());
        map.insert("LUL".to_owned(), "https://cdn.7tv.app/emote/dup/2x.webp".to_owned());
        merge_word_emotes(&msg.body, &map, &mut msg.emotes);
        assert_eq!(msg.emotes.len(), 3);
        assert_eq!((msg.emotes[2].start_char, msg.emotes[2].end_char), (8, 11));
        assert!(msg.emotes[2].url.contains("7tv.app"));
    }

    #[test]
    fn parses_twitch_ping_and_usernotice_sub_event() {
        assert_eq!(
            parse_twitch_irc_line("PING :tmi.twitch.tv\r\n"),
            TwitchParsedLine::Ping(":tmi.twitch.tv".to_owned())
        );

        let sub_line = "@display-name=Kairo;msg-id=subgift;system-msg=Kairo\\ssubscribed\\sat\\sTier\\s1. :tmi.twitch.tv USERNOTICE #rustcast";
        assert_eq!(
            parse_twitch_irc_line(sub_line),
            TwitchParsedLine::Activity(UnifiedActivityEvent {
                platform: ChatPlatform::Twitch,
                kind: ActivityKind::GiftSub,
                user: "Kairo".to_owned(),
                action: "subscribed at Tier 1.".to_owned(),
                age: "now".to_owned(),
            })
        );
    }

    #[test]
    fn twitch_oauth_strip_language_and_tag_sanitization_work() {
        assert_eq!(strip_twitch_oauth_prefix("oauth:abc123"), "abc123");
        assert_eq!(strip_twitch_oauth_prefix("Bearer xyz789"), "xyz789");
        assert_eq!(language_to_iso_code("English"), Some("en"));
        assert_eq!(language_to_iso_code("Japanese"), Some("ja"));
        assert_eq!(language_to_iso_code("Other"), None);
        let tags = sanitize_twitch_tags(&[
            "  Ranked FPS! ".to_owned(),
            "rankedfps".to_owned(),
            "No-Backseating".to_owned(),
        ]);
        assert_eq!(tags, vec!["RankedFPS".to_owned(), "NoBackseating".to_owned()]);
    }

    #[test]
    fn parses_twitch_bits_cheer_as_chat_and_activity() {
        let line = "@bits=500;color=#9146FF;display-name=Kaiser :kaiser!k@k.tmi.twitch.tv PRIVMSG #friend :Cheer500 insane clutch!\r\n";
        match parse_twitch_irc_line(line) {
            TwitchParsedLine::ChatAndActivity(msg, act) => {
                assert_eq!(msg.author, "Kaiser");
                assert!(msg.badges.contains(&ChatBadge::Bits));
                assert_eq!(act.kind, ActivityKind::Bits);
                assert_eq!(act.user, "Kaiser");
                assert_eq!(act.action, "cheered 500 Bits on Twitch");
            }
            other => panic!("expected ChatAndActivity, got {other:?}"),
        }
    }

    #[test]
    fn parses_twitch_eventsub_welcome_follow_and_reconnect() {
        let welcome = r#"{"metadata":{"message_type":"session_welcome"},"payload":{"session":{"id":"sess_123"}}}"#;
        assert_eq!(
            parse_twitch_eventsub_message(welcome),
            TwitchEventSubAction::Welcome {
                session_id: "sess_123".to_owned()
            }
        );

        let follow = r#"{"metadata":{"message_id":"msg_99","message_type":"notification","subscription_type":"channel.follow"},"payload":{"event":{"user_login":"kaiser","user_name":"Kaiser"}}}"#;
        assert_eq!(
            parse_twitch_eventsub_message(follow),
            TwitchEventSubAction::Follow {
                message_id: "msg_99".to_owned(),
                event: UnifiedActivityEvent {
                    platform: ChatPlatform::Twitch,
                    kind: ActivityKind::Follow,
                    user: "Kaiser".to_owned(),
                    action: "just followed on Twitch".to_owned(),
                    age: "now".to_owned(),
                }
            }
        );

        let reconnect = r#"{"metadata":{"message_type":"session_reconnect"},"payload":{"session":{"reconnect_url":"wss://eventsub.wss.twitch.tv/ws?id=abc"}}}"#;
        assert_eq!(
            parse_twitch_eventsub_message(reconnect),
            TwitchEventSubAction::Reconnect {
                url: "wss://eventsub.wss.twitch.tv/ws?id=abc".to_owned()
            }
        );
    }

    #[test]
    fn parses_ttg_status_pending_authorized_and_expired() {
        let pending = r#"{"error":3,"id":"abc","message":"Not authorized yet","success":false}"#;
        assert_eq!(parse_ttg_status_json(pending).unwrap(), None);

        let authed = r#"{"success":true,"token":"tok_live_123","refresh":"ref_456","username":"kkaiserr1"}"#;
        assert_eq!(
            parse_ttg_status_json(authed).unwrap(),
            Some(TwitchOAuthGrant {
                access_token: "tok_live_123".to_owned(),
                refresh_token: Some("ref_456".to_owned()),
                username: Some("kkaiserr1".to_owned()),
            })
        );

        let authed_alt = r#"{"success":true,"access_token":"oauth:tok_alt","refresh_token":"ref_alt"}"#;
        assert_eq!(
            parse_ttg_status_json(authed_alt).unwrap(),
            Some(TwitchOAuthGrant {
                access_token: "tok_alt".to_owned(),
                refresh_token: Some("ref_alt".to_owned()),
                username: None,
            })
        );

        let expired = r#"{"error":4,"message":"Workflow expired","success":false}"#;
        assert!(parse_ttg_status_json(expired).is_err());
    }
}
