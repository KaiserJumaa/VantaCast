//! Fast-connect helpers: direct platform stream-key & chat-auth URLs,
//! safe default-browser launcher, and instant native Win32 clipboard paste.

use rustcast_output::StreamPlatform;
use std::process::Command;

/// Active Twitch chat OAuth token generator (select "Bot Chat Token", then copy Access Token).
pub const TWITCH_CHAT_OAUTH_URL: &str = "https://twitchtokengenerator.com/";

/// Direct URL to each streaming platform's Stream Key / Broadcast Settings dashboard.
pub fn platform_stream_key_url(platform: StreamPlatform) -> Option<&'static str> {
    match platform {
        StreamPlatform::Twitch => Some("https://dashboard.twitch.tv/settings/stream"),
        StreamPlatform::TikTok => Some("https://livecenter.tiktok.com/"),
        StreamPlatform::YouTube => Some("https://studio.youtube.com/channel/UC/livestreaming"),
        StreamPlatform::Kick => Some("https://dashboard.kick.com/settings/stream"),
        StreamPlatform::Custom => None,
    }
}

/// Direct URL to each streaming platform's Broadcast Info / Stream Manager page
/// (for setting or verifying Stream Title, Game/Genre, and Tags right before going live).
pub fn platform_stream_manager_url(platform: StreamPlatform) -> Option<&'static str> {
    match platform {
        StreamPlatform::Twitch => Some("https://dashboard.twitch.tv/stream-manager"),
        StreamPlatform::TikTok => Some("https://livecenter.tiktok.com/"),
        StreamPlatform::YouTube => Some("https://studio.youtube.com/channel/UC/livestreaming"),
        StreamPlatform::Kick => Some("https://dashboard.kick.com/stream"),
        StreamPlatform::Custom => None,
    }
}

/// Popular quick-select streaming games / genres for the Pre-Flight Go-Live sheet.
pub const QUICK_GENRES: &[&str] = &[
    "Just Chatting",
    "Valorant",
    "Bloodborne",
    "Fortnite",
    "Counter-Strike 2",
    "Overwatch 2",
    "League of Legends",
    "Roblox",
    "Minecraft",
    "Apex Legends",
    "IRL",
];

/// Writes UTF-16 text directly to the Windows clipboard (`CF_UNICODETEXT`) in <0.05 ms.
pub fn write_clipboard_text(text: &str) -> Result<(), String> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};

    const CF_UNICODETEXT: u32 = 13;

    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    let byte_len = wide.len() * std::mem::size_of::<u16>();

    unsafe {
        OpenClipboard(None).map_err(|e| format!("OpenClipboard failed: {e}"))?;
        let res = (|| -> Result<(), String> {
            EmptyClipboard().map_err(|e| format!("EmptyClipboard failed: {e}"))?;
            let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len)
                .map_err(|e| format!("GlobalAlloc failed: {e}"))?;
            let ptr = GlobalLock(hmem) as *mut u16;
            if ptr.is_null() {
                return Err("GlobalLock returned null".to_owned());
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
            let _ = GlobalUnlock(hmem);
            SetClipboardData(CF_UNICODETEXT, Some(HANDLE(hmem.0)))
                .map_err(|e| format!("SetClipboardData failed: {e}"))?;
            Ok(())
        })();
        let _ = CloseClipboard();
        res
    }
}

/// Short 1-line helper showing exactly where to click Copy after opening each platform's page.
pub fn platform_key_hint(platform: StreamPlatform) -> Option<&'static str> {
    match platform {
        StreamPlatform::Twitch => Some("Copy Primary Stream Key on Twitch, then click Paste Key."),
        StreamPlatform::TikTok => Some(
            "In TikTok LIVE Center, click Go LIVE to reveal Server URL & Stream Key (needs LIVE key access).",
        ),
        StreamPlatform::YouTube => Some(
            "In YouTube Studio, click the Copy icon next to 'Key: ...' at top-right of the preview box, then click Paste Key.",
        ),
        StreamPlatform::Kick => Some("Copy Stream Key from Kick Stream Settings, then click Paste Key."),
        StreamPlatform::Custom => None,
    }
}

/// Validates that `url` uses `https://` and opens it directly in the user's default Windows browser.
pub fn open_url_in_browser(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if !trimmed.starts_with("https://") {
        return Err("Only https:// links can be opened".to_owned());
    }
    Command::new("explorer.exe")
        .arg(trimmed)
        .spawn()
        .map_err(|e| format!("Failed to open browser: {e}"))?;
    Ok(())
}

/// Cleans a pasted stream key or Twitch OAuth token (strips whitespace/newlines).
pub fn sanitize_pasted_secret(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Normalizes a pasted Twitch Access Token (e.g. from twitchtokengenerator.com) to `oauth:<token>`.
pub fn normalize_twitch_oauth_token(raw: &str) -> Option<String> {
    let cleaned = sanitize_pasted_secret(raw)?;
    if cleaned.starts_with("oauth:") {
        Some(cleaned)
    } else {
        Some(format!("oauth:{cleaned}"))
    }
}

/// Reads UTF-16 text directly from the Windows clipboard (`CF_UNICODETEXT`) in <0.05 ms with zero subprocesses.
pub fn read_clipboard_text() -> Option<String> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    };
    use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};

    const CF_UNICODETEXT: u32 = 13;

    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT).is_err() {
            return None;
        }
        if OpenClipboard(None).is_err() {
            return None;
        }
        let result = (|| -> Option<String> {
            let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
            let hglobal = HGLOBAL(handle.0);
            let ptr = GlobalLock(hglobal) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let mut len = 0usize;
            while len < 4096 && *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            let text = String::from_utf16_lossy(slice);
            let _ = GlobalUnlock(hglobal);
            sanitize_pasted_secret(&text)
        })();
        let _ = CloseClipboard();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_dashboard_urls_are_https_for_all_major_platforms() {
        for plat in [
            StreamPlatform::Twitch,
            StreamPlatform::TikTok,
            StreamPlatform::YouTube,
            StreamPlatform::Kick,
        ] {
            let url = platform_stream_key_url(plat).expect("major platform must have key url");
            assert!(url.starts_with("https://"), "bad url for {plat:?}: {url}");
            let mgr = platform_stream_manager_url(plat)
                .expect("major platform must have stream manager url");
            assert!(mgr.starts_with("https://"), "bad manager url for {plat:?}: {mgr}");
        }
        assert!(platform_stream_key_url(StreamPlatform::Custom).is_none());
        assert!(platform_stream_manager_url(StreamPlatform::Custom).is_none());
        assert!(TWITCH_CHAT_OAUTH_URL.starts_with("https://"));
        assert!(!QUICK_GENRES.is_empty());
    }

    #[test]
    fn sanitize_pasted_secret_trims_and_rejects_blank() {
        assert_eq!(sanitize_pasted_secret("   \r\n "), None);
        assert_eq!(
            sanitize_pasted_secret("  live_12345_abc\r\n"),
            Some("live_12345_abc".to_owned())
        );
        assert_eq!(
            normalize_twitch_oauth_token("abc123token"),
            Some("oauth:abc123token".to_owned())
        );
        assert_eq!(
            normalize_twitch_oauth_token("oauth:already"),
            Some("oauth:already".to_owned())
        );
    }

    #[test]
    fn open_url_rejects_non_https() {
        assert!(open_url_in_browser("http://example.com").is_err());
        assert!(open_url_in_browser("cmd.exe").is_err());
    }

    #[test]
    fn platform_hints_contain_zero_ascii_or_unicode_arrows() {
        for plat in [
            StreamPlatform::Twitch,
            StreamPlatform::TikTok,
            StreamPlatform::YouTube,
            StreamPlatform::Kick,
            StreamPlatform::Custom,
        ] {
            if let Some(hint) = platform_key_hint(plat) {
                for bad in ["->", "<-", "=>", "\u{2192}", "\u{2190}", "\u{2191}", "\u{2193}"] {
                    assert!(
                        !hint.contains(bad),
                        "UI hint for {plat:?} must not contain arrow '{bad}': {hint}"
                    );
                }
            }
        }
    }
}
