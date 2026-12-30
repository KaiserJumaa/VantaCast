//! Real-time YouTube Live Chat connector using YouTube's public InnerTube JSON endpoints
//! (`resolve_url` -> `next` -> `live_chat/get_live_chat`) — zero login and zero API key needed.

use crate::{
    ActivityKind, ChatBadge, ChatError, ChatEvent, ChatPlatform, PlatformConnectionState,
    UnifiedActivityEvent, UnifiedChatMessage, set_status,
};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const DEFAULT_YOUTUBE_RGB: [u8; 3] = [255, 86, 86];
const INNERTUBE_CLIENT_VERSION: &str = "2.20260101.00.00";

/// Normalized YouTube target: either a direct 11-char video ID or a channel URL to resolve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum YouTubeTarget {
    VideoId(String),
    ResolveUrl(String),
}

/// Parses a YouTube `@handle`, channel live URL, `watch?v=...`, `youtu.be/...`, or bare video ID.
pub fn normalize_youtube_target(input: &str) -> Result<YouTubeTarget, ChatError> {
    let s = input.trim();
    if s.is_empty() {
        return Err(ChatError::InvalidTarget(
            "YouTube channel @handle or live URL cannot be empty".to_owned(),
        ));
    }

    // Direct 11-char video ID
    if s.len() == 11
        && !s.starts_with('@')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Ok(YouTubeTarget::VideoId(s.to_owned()));
    }

    // Extract video ID from watch?v= or /live/ or youtu.be/
    if let Some(id) = extract_video_id_from_url(s) {
        return Ok(YouTubeTarget::VideoId(id));
    }

    // Channel handle or full URL -> resolve via InnerTube `navigation/resolve_url`
    if s.starts_with("http://") || s.starts_with("https://") {
        let mut url = s.trim_end_matches('/').to_owned();
        if !url.ends_with("/live") && !url.contains("watch?v=") {
            url.push_str("/live");
        }
        return Ok(YouTubeTarget::ResolveUrl(url));
    }

    let handle = s.trim_start_matches('@');
    if handle.is_empty()
        || !handle
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
    {
        return Err(ChatError::InvalidTarget(format!(
            "invalid YouTube channel or URL: '{input}'"
        )));
    }
    Ok(YouTubeTarget::ResolveUrl(format!(
        "https://www.youtube.com/@{handle}/live"
    )))
}

fn extract_video_id_from_url(url: &str) -> Option<String> {
    if let Some(idx) = url.find("v=") {
        let cand: String = url[idx + 2..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        if cand.len() == 11 {
            return Some(cand);
        }
    }
    for marker in ["youtu.be/", "youtube.com/live/"] {
        if let Some(idx) = url.find(marker) {
            let cand: String = url[idx + marker.len()..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .collect();
            if cand.len() == 11 {
                return Some(cand);
            }
        }
    }
    None
}

/// Parsed batch from one `get_live_chat` JSON response.
#[derive(Debug, Default)]
pub struct YouTubeChatBatch {
    pub events: Vec<(String, ChatEvent)>,
    pub next_continuation: Option<String>,
    pub timeout_ms: u64,
}

/// Parses a `youtubei/v1/live_chat/get_live_chat` JSON response into chat/activity events + next continuation.
pub fn parse_youtube_chat_response(val: &Value) -> YouTubeChatBatch {
    let mut batch = YouTubeChatBatch {
        events: Vec::new(),
        next_continuation: None,
        timeout_ms: 2500,
    };

    let cont_root = match val.pointer("/continuationContents/liveChatContinuation") {
        Some(v) => v,
        None => return batch,
    };

    if let Some(conts) = cont_root.get("continuations").and_then(Value::as_array) {
        for c in conts {
            for key in [
                "invalidationContinuationData",
                "timedContinuationData",
                "reloadContinuationData",
            ] {
                if let Some(data) = c.get(key) {
                    if let Some(tok) = data.get("continuation").and_then(Value::as_str) {
                        batch.next_continuation = Some(tok.to_owned());
                    }
                    if let Some(ms) = data.get("timeoutMs").and_then(Value::as_u64) {
                        batch.timeout_ms = ms.clamp(1000, 10_000);
                    }
                    break;
                }
            }
        }
    }

    if let Some(actions) = cont_root.get("actions").and_then(Value::as_array) {
        for act in actions {
            let Some(item) = act.pointer("/addChatItemAction/item") else {
                continue;
            };

            if let Some(text_msg) = item.get("liveChatTextMessageRenderer") {
                let id = text_msg
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let author = text_msg
                    .pointer("/authorName/simpleText")
                    .and_then(Value::as_str)
                    .unwrap_or("YouTube Viewer")
                    .to_owned();
                let body = extract_runs_text(text_msg.get("message"));
                if body.is_empty() {
                    continue;
                }
                let badges = extract_yt_badges(text_msg.get("authorBadges"));
                batch.events.push((
                    id,
                    ChatEvent::Message(UnifiedChatMessage {
                        platform: ChatPlatform::YouTube,
                        author,
                        author_rgb: DEFAULT_YOUTUBE_RGB,
                        badges,
                        body,
                        emotes: Vec::new(),
                    }),
                ));
            } else if let Some(paid) = item.get("liveChatPaidMessageRenderer") {
                let id = paid
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let author = paid
                    .pointer("/authorName/simpleText")
                    .and_then(Value::as_str)
                    .unwrap_or("YouTube Viewer")
                    .to_owned();
                let amount = paid
                    .pointer("/purchaseAmountText/simpleText")
                    .and_then(Value::as_str)
                    .unwrap_or("Super Chat");
                let msg = extract_runs_text(paid.get("message"));
                let action = if msg.is_empty() {
                    format!("sent Super Chat ({amount})")
                } else {
                    format!("Super Chat ({amount}): {msg}")
                };
                batch.events.push((
                    id,
                    ChatEvent::Activity(UnifiedActivityEvent {
                        platform: ChatPlatform::YouTube,
                        kind: ActivityKind::Bits,
                        user: author,
                        action,
                        age: "now".to_owned(),
                    }),
                ));
            } else if let Some(member) = item.get("liveChatMembershipItemRenderer") {
                let id = member
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let author = member
                    .pointer("/authorName/simpleText")
                    .and_then(Value::as_str)
                    .unwrap_or("YouTube Member")
                    .to_owned();
                let header = extract_runs_text(member.get("headerSubtext"));
                let action = if header.is_empty() {
                    "became a YouTube Member".to_owned()
                } else {
                    header
                };
                batch.events.push((
                    id,
                    ChatEvent::Activity(UnifiedActivityEvent {
                        platform: ChatPlatform::YouTube,
                        kind: ActivityKind::Sub,
                        user: author,
                        action,
                        age: "now".to_owned(),
                    }),
                ));
            }
        }
    }

    batch
}

fn extract_runs_text(msg: Option<&Value>) -> String {
    let Some(runs) = msg.and_then(|m| m.get("runs")).and_then(Value::as_array) else {
        return msg
            .and_then(|m| m.get("simpleText"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
    };
    let mut out = String::new();
    for r in runs {
        if let Some(t) = r.get("text").and_then(Value::as_str) {
            out.push_str(t);
        } else if let Some(sc) = r
            .pointer("/emoji/shortcuts/0")
            .and_then(Value::as_str)
        {
            out.push_str(sc);
        }
    }
    out.trim().to_owned()
}

fn extract_yt_badges(badges_val: Option<&Value>) -> Vec<ChatBadge> {
    let mut out = Vec::new();
    let Some(arr) = badges_val.and_then(Value::as_array) else {
        return out;
    };
    for b in arr {
        let icon_type = b
            .pointer("/liveChatAuthorBadgeRenderer/icon/iconType")
            .and_then(Value::as_str)
            .unwrap_or("");
        let tooltip = b
            .pointer("/liveChatAuthorBadgeRenderer/tooltip")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();

        let badge = if icon_type == "OWNER" || tooltip.contains("owner") {
            Some(ChatBadge::Broadcaster)
        } else if icon_type == "MODERATOR" || tooltip.contains("moderator") {
            Some(ChatBadge::Moderator)
        } else if tooltip.contains("member") || b.pointer("/liveChatAuthorBadgeRenderer/customThumbnail").is_some() {
            Some(ChatBadge::Subscriber)
        } else {
            None
        };
        if let Some(cb) = badge
            && !out.contains(&cb)
        {
            out.push(cb);
        }
    }
    out
}

pub(crate) fn spawn_youtube_worker(
    display_label: String,
    target: YouTubeTarget,
    event_tx: crate::ChatEventSender,
    status_slot: Arc<Mutex<PlatformConnectionState>>,
    stop_flag: Arc<AtomicBool>,
) -> Result<JoinHandle<()>, ChatError> {
    thread::Builder::new()
        .name("rustcast-chat-yt".to_owned())
        .spawn(move || {
            run_youtube_loop(display_label, target, event_tx, status_slot, stop_flag);
        })
        .map_err(|e| ChatError::Connection(e.to_string()))
}

fn run_youtube_loop(
    display_label: String,
    target: YouTubeTarget,
    event_tx: crate::ChatEventSender,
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
                ChatPlatform::YouTube,
                PlatformConnectionState::Error(format!("runtime error: {e}")),
            );
            return;
        }
    };

    rt.block_on(async move {
        let client = match reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36")
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                set_status(
                    &status_slot,
                    &event_tx,
                    ChatPlatform::YouTube,
                    PlatformConnectionState::Error(e.to_string()),
                );
                return;
            }
        };

        let ctx_json = json!({
            "client": {
                "clientName": "WEB",
                "clientVersion": INNERTUBE_CLIENT_VERSION
            }
        });

        let mut seen_ids: HashSet<String> = HashSet::new();

        while !stop_flag.load(Ordering::Acquire) {
            set_status(
                &status_slot,
                &event_tx,
                ChatPlatform::YouTube,
                PlatformConnectionState::Connecting,
            );

            // 1. Resolve video ID if user gave @handle/URL
            let video_id = match &target {
                YouTubeTarget::VideoId(id) => Some(id.clone()),
                YouTubeTarget::ResolveUrl(url) => {
                    let body = json!({ "context": ctx_json, "url": url });
                    match client
                        .post("https://www.youtube.com/youtubei/v1/navigation/resolve_url")
                        .json(&body)
                        .send()
                        .await
                    {
                        Ok(resp) => match resp.json::<Value>().await {
                            Ok(v) => v
                                .pointer("/endpoint/watchEndpoint/videoId")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            Err(_) => None,
                        },
                        Err(err) => {
                            set_status(
                                &status_slot,
                                &event_tx,
                                ChatPlatform::YouTube,
                                PlatformConnectionState::Error(err.to_string()),
                            );
                            None
                        }
                    }
                }
            };

            let Some(vid) = video_id else {
                set_status(
                    &status_slot,
                    &event_tx,
                    ChatPlatform::YouTube,
                    PlatformConnectionState::Error(format!(
                        "No live stream found for {display_label}"
                    )),
                );
                sleep_async_interruptible(Duration::from_secs(8), &stop_flag).await;
                continue;
            };

            // 2. Fetch initial liveChatRenderer continuation token via `youtubei/v1/next`
            let next_body = json!({ "context": ctx_json, "videoId": vid });
            let initial_cont = match client
                .post("https://www.youtube.com/youtubei/v1/next")
                .json(&next_body)
                .send()
                .await
            {
                Ok(resp) => match resp.json::<Value>().await {
                    Ok(v) => v
                        .pointer("/contents/twoColumnWatchNextResults/conversationBar/liveChatRenderer/continuations/0/reloadContinuationData/continuation")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    Err(_) => None,
                },
                Err(err) => {
                    set_status(
                        &status_slot,
                        &event_tx,
                        ChatPlatform::YouTube,
                        PlatformConnectionState::Error(err.to_string()),
                    );
                    None
                }
            };

            let Some(mut continuation) = initial_cont else {
                set_status(
                    &status_slot,
                    &event_tx,
                    ChatPlatform::YouTube,
                    PlatformConnectionState::Error("Live chat not active on this video".to_owned()),
                );
                sleep_async_interruptible(Duration::from_secs(8), &stop_flag).await;
                continue;
            };

            set_status(
                &status_slot,
                &event_tx,
                ChatPlatform::YouTube,
                PlatformConnectionState::Connected(display_label.clone()),
            );

            // 3. Poll `get_live_chat` cleanly using YouTube's continuation token
            let mut first_batch = true;
            loop {
                if stop_flag.load(Ordering::Acquire) {
                    return;
                }

                let req_body = json!({
                    "context": ctx_json,
                    "continuation": continuation
                });

                match client
                    .post("https://www.youtube.com/youtubei/v1/live_chat/get_live_chat")
                    .json(&req_body)
                    .send()
                    .await
                {
                    Ok(resp) => match resp.json::<Value>().await {
                        Ok(val) => {
                            let batch = parse_youtube_chat_response(&val);
                            let total = batch.events.len();
                            // On the very first backfill batch, only show the last 12 recent messages
                            let skip = if first_batch && total > 12 {
                                total - 12
                            } else {
                                0
                            };
                            first_batch = false;

                            for (idx, (id, ev)) in batch.events.into_iter().enumerate() {
                                if !id.is_empty() && !seen_ids.insert(id) {
                                    continue;
                                }
                                if idx >= skip {
                                    let _ = event_tx.send(ev);
                                }
                            }
                            if seen_ids.len() > 800 {
                                seen_ids.clear();
                            }

                            if let Some(next) = batch.next_continuation {
                                continuation = next;
                                sleep_async_interruptible(
                                    Duration::from_millis(batch.timeout_ms),
                                    &stop_flag,
                                )
                                .await;
                            } else {
                                break;
                            }
                        }
                        Err(_) => break,
                    },
                    Err(err) => {
                        if !stop_flag.load(Ordering::Acquire) {
                            tracing::warn!(%err, "YouTube chat poll error");
                        }
                        break;
                    }
                }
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

    #[test]
    fn normalizes_youtube_handles_urls_and_video_ids() {
        assert_eq!(
            normalize_youtube_target("@LofiGirl").unwrap(),
            YouTubeTarget::ResolveUrl("https://www.youtube.com/@LofiGirl/live".to_owned())
        );
        assert_eq!(
            normalize_youtube_target("https://www.youtube.com/watch?v=4t4AQ15yj1M").unwrap(),
            YouTubeTarget::VideoId("4t4AQ15yj1M".to_owned())
        );
        assert_eq!(
            normalize_youtube_target("https://youtu.be/4t4AQ15yj1M?si=abc").unwrap(),
            YouTubeTarget::VideoId("4t4AQ15yj1M".to_owned())
        );
        assert_eq!(
            normalize_youtube_target("4t4AQ15yj1M").unwrap(),
            YouTubeTarget::VideoId("4t4AQ15yj1M".to_owned())
        );
        assert!(normalize_youtube_target("   ").is_err());
    }

    #[test]
    fn parses_youtube_innertube_chat_and_superchat_json() {
        let sample = json!({
            "continuationContents": {
                "liveChatContinuation": {
                    "continuations": [{
                        "invalidationContinuationData": {
                            "continuation": "NEXT_TOKEN_123",
                            "timeoutMs": 2000
                        }
                    }],
                    "actions": [
                        {
                            "addChatItemAction": {
                                "item": {
                                    "liveChatTextMessageRenderer": {
                                        "id": "yt_1",
                                        "authorName": { "simpleText": "LofiFan" },
                                        "message": { "runs": [{ "text": "Clean rust stream!" }] },
                                        "authorBadges": [{
                                            "liveChatAuthorBadgeRenderer": {
                                                "icon": { "iconType": "MODERATOR" },
                                                "tooltip": "Moderator"
                                            }
                                        }]
                                    }
                                }
                            }
                        },
                        {
                            "addChatItemAction": {
                                "item": {
                                    "liveChatPaidMessageRenderer": {
                                        "id": "yt_2",
                                        "authorName": { "simpleText": "BigDonor" },
                                        "purchaseAmountText": { "simpleText": "$5.00" },
                                        "message": { "runs": [{ "text": "Keep it up" }] }
                                    }
                                }
                            }
                        }
                    ]
                }
            }
        });

        let batch = parse_youtube_chat_response(&sample);
        assert_eq!(batch.next_continuation.as_deref(), Some("NEXT_TOKEN_123"));
        assert_eq!(batch.timeout_ms, 2000);
        assert_eq!(batch.events.len(), 2);
        assert_eq!(
            batch.events[0].1,
            ChatEvent::Message(UnifiedChatMessage {
                platform: ChatPlatform::YouTube,
                author: "LofiFan".to_owned(),
                author_rgb: DEFAULT_YOUTUBE_RGB,
                badges: vec![ChatBadge::Moderator],
                body: "Clean rust stream!".to_owned(),
                emotes: Vec::new(),
            })
        );
        assert_eq!(
            batch.events[1].1,
            ChatEvent::Activity(UnifiedActivityEvent {
                platform: ChatPlatform::YouTube,
                kind: ActivityKind::Bits,
                user: "BigDonor".to_owned(),
                action: "Super Chat ($5.00): Keep it up".to_owned(),
                age: "now".to_owned(),
            })
        );
    }
}
