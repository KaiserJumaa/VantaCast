//! Pure-Rust Twitch IRC over TLS WebSocket (`wss://irc-ws.chat.twitch.tv:443`).
//!
//! Supports:
//! - Instant read-only connection with zero login (`justinfan<rand>`)
//! - Optional authenticated mode (`username` + `oauth:...`) for sending replies
//! - IRCv3 tags (`display-name`, `color`, `badges`) & `USERNOTICE` subs/raids -> Activity Feed

use crate::{
    ActivityKind, ChatBadge, ChatError, ChatEvent, ChatPlatform, PlatformConnectionState,
    UnifiedActivityEvent, UnifiedChatMessage, set_status,
};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, connect};

const TWITCH_IRC_WS_URL: &str = "wss://irc-ws.chat.twitch.tv:443";
const DEFAULT_TWITCH_RGB: [u8; 3] = [169, 112, 255];

/// Result of parsing one IRC line from Twitch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TwitchParsedLine {
    Ping(String),
    Chat(UnifiedChatMessage),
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
            let clean_body = body
                .strip_prefix("\x01ACTION ")
                .and_then(|s| s.strip_suffix('\x01'))
                .map(|s| format!("* {s}"))
                .unwrap_or(body);

            TwitchParsedLine::Chat(UnifiedChatMessage {
                platform: ChatPlatform::Twitch,
                author,
                author_rgb: color_rgb,
                badges,
                body: clean_body,
            })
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

pub(crate) fn spawn_twitch_worker(
    channel: String,
    username: Option<String>,
    oauth_token: Option<String>,
    event_tx: Sender<ChatEvent>,
    status_slot: Arc<Mutex<PlatformConnectionState>>,
    outbound_rx: Receiver<String>,
    stop_flag: Arc<AtomicBool>,
) -> Result<JoinHandle<()>, ChatError> {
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
    event_tx: Sender<ChatEvent>,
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
                                match parse_twitch_irc_line(line) {
                                    TwitchParsedLine::Ping(payload) => {
                                        let _ = ws.send(Message::Text(
                                            format!("PONG {payload}").into(),
                                        ));
                                    }
                                    TwitchParsedLine::Chat(msg) => {
                                        let _ = event_tx.send(ChatEvent::Message(msg));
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
            })
        );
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
}
