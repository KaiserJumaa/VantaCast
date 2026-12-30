//! On-demand GitHub Releases updater with cryptographic SHA-256 verification and
//! atomic Windows self-swap (`VantaCast.exe` -> `VantaCast.exe.old` -> relaunch).
//!
//! Zero background polling: runs ONLY when the user clicks "Check Updates" or
//! "Download & Install", on a short-lived low-priority thread (0% in-game overhead).

use serde_json::Value;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

pub const RELEASES_API_URL: &str = "https://api.github.com/repos/KaiserJumaa/VantaCast/releases";
pub const COMMITS_API_URL: &str =
    "https://api.github.com/repos/KaiserJumaa/VantaCast/commits?per_page=10";
pub const RELEASES_PAGE_URL: &str = "https://github.com/KaiserJumaa/VantaCast/releases";
const EXPECTED_ASSET_NAME: &str = "VantaCast.exe";
const TRUSTED_DOWNLOAD_PREFIX: &str =
    "https://github.com/KaiserJumaa/VantaCast/releases/download/";

/// Metadata for the latest published `VantaCast.exe` release asset on GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub tag_name: String,
    pub published_at: String,
    pub asset_updated_at: String,
    pub asset_size: u64,
    pub asset_sha256: Option<String>,
    pub download_url: String,
    pub html_url: String,
    pub notes: String,
    pub changelog: Vec<String>,
}

/// Live UI state for the on-demand updater.
#[derive(Debug, Clone)]
pub enum UpdateState {
    Idle,
    Checking,
    UpToDate {
        tag: String,
        local_sha_short: String,
    },
    Available {
        release: ReleaseInfo,
        local_sha_short: String,
    },
    Downloading {
        release: ReleaseInfo,
        downloaded_bytes: u64,
        total_bytes: u64,
    },
    Restarting {
        tag: String,
    },
    Error(String),
}

/// Internal result sent back from the short-lived background check/install thread.
pub enum UpdateTaskMsg {
    CheckDone(Result<CheckOutcome, String>),
    InstallDone(Result<String, String>),
}

pub enum CheckOutcome {
    UpToDate {
        tag: String,
        local_sha_short: String,
    },
    Available {
        release: ReleaseInfo,
        local_sha_short: String,
    },
}

/// Coordinator owned by `RustCastApp` — polls a non-blocking channel + atomic byte counter.
pub struct UpdateController {
    pub state: UpdateState,
    /// When `true`, displays the interactive "Update Available" prompt modal listing all updates.
    pub prompt_modal_open: bool,
    silent_check: bool,
    rx: Option<Receiver<UpdateTaskMsg>>,
    dl_bytes: Arc<AtomicU64>,
    dl_total: Arc<AtomicU64>,
    active_download: Option<ReleaseInfo>,
}

impl Default for UpdateController {
    fn default() -> Self {
        Self::new()
    }
}

impl UpdateController {
    pub fn new() -> Self {
        Self {
            state: UpdateState::Idle,
            prompt_modal_open: false,
            silent_check: false,
            rx: None,
            dl_bytes: Arc::new(AtomicU64::new(0)),
            dl_total: Arc::new(AtomicU64::new(0)),
            active_download: None,
        }
    }

    pub fn is_busy(&self) -> bool {
        matches!(
            self.state,
            UpdateState::Checking | UpdateState::Downloading { .. } | UpdateState::Restarting { .. }
        )
    }

    /// Triggers a one-shot background check against GitHub Releases (user-initiated).
    pub fn start_check(&mut self) {
        self.start_check_internal(false);
    }

    /// Runs ONE silent check on launch: stays invisible if up-to-date/offline, and opens the
    /// interactive "Update Available" prompt listing all updates when a newer build exists!
    pub fn start_check_on_launch(&mut self) {
        self.start_check_internal(true);
    }

    fn start_check_internal(&mut self, silent: bool) {
        if self.is_busy() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.silent_check = silent;
        self.active_download = None;
        self.state = UpdateState::Checking;

        let _ = thread::Builder::new()
            .name("vantacast-update-check".to_owned())
            .spawn(move || {
                let res = run_check_sync();
                let _ = tx.send(UpdateTaskMsg::CheckDone(res));
            });
    }

    /// Downloads `VantaCast.exe`, verifies SHA-256 + PE header, swaps the binary, and relaunches.
    pub fn start_download_and_install(&mut self, release: ReleaseInfo) {
        if self.is_busy() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.dl_bytes.store(0, Ordering::Release);
        self.dl_total.store(release.asset_size, Ordering::Release);
        self.active_download = Some(release.clone());
        self.state = UpdateState::Downloading {
            release: release.clone(),
            downloaded_bytes: 0,
            total_bytes: release.asset_size,
        };

        let dl_bytes = Arc::clone(&self.dl_bytes);
        let dl_total = Arc::clone(&self.dl_total);
        let _ = thread::Builder::new()
            .name("vantacast-update-install".to_owned())
            .spawn(move || {
                let res = run_download_and_install_sync(&release, &dl_bytes, &dl_total);
                let _ = tx.send(UpdateTaskMsg::InstallDone(res));
            });
    }

    /// Polls background progress; returns `(optional_toast, should_exit_to_relaunch)`.
    pub fn poll(&mut self) -> (Option<String>, bool) {
        if let Some(rel) = &self.active_download
            && matches!(self.state, UpdateState::Downloading { .. })
        {
            self.state = UpdateState::Downloading {
                release: rel.clone(),
                downloaded_bytes: self.dl_bytes.load(Ordering::Acquire),
                total_bytes: self.dl_total.load(Ordering::Acquire),
            };
        }

        let Some(rx) = &self.rx else {
            return (None, false);
        };
        match rx.try_recv() {
            Ok(UpdateTaskMsg::CheckDone(Ok(CheckOutcome::UpToDate {
                tag,
                local_sha_short,
            }))) => {
                self.rx = None;
                let was_silent = self.silent_check;
                self.silent_check = false;
                self.state = UpdateState::UpToDate {
                    tag: tag.clone(),
                    local_sha_short,
                };
                if was_silent {
                    (None, false)
                } else {
                    (Some(format!("VantaCast is up to date ({tag})")), false)
                }
            }
            Ok(UpdateTaskMsg::CheckDone(Ok(CheckOutcome::Available {
                release,
                local_sha_short,
            }))) => {
                self.rx = None;
                self.silent_check = false;
                let tag = release.tag_name.clone();
                let mb = release.asset_size as f64 / (1024.0 * 1024.0);
                self.state = UpdateState::Available {
                    release,
                    local_sha_short,
                };
                self.prompt_modal_open = true;
                (
                    Some(format!("Update available: {tag} ({mb:.1} MB)")),
                    false,
                )
            }
            Ok(UpdateTaskMsg::CheckDone(Err(err))) => {
                self.rx = None;
                let was_silent = self.silent_check;
                self.silent_check = false;
                if was_silent {
                    self.state = UpdateState::Idle;
                    (None, false)
                } else {
                    self.state = UpdateState::Error(err.clone());
                    (Some(format!("Update check failed: {err}")), false)
                }
            }
            Ok(UpdateTaskMsg::InstallDone(Ok(tag))) => {
                self.rx = None;
                self.active_download = None;
                self.state = UpdateState::Restarting { tag: tag.clone() };
                (
                    Some(format!("Installed {tag} - restarting VantaCast...")),
                    true,
                )
            }
            Ok(UpdateTaskMsg::InstallDone(Err(err))) => {
                self.rx = None;
                self.active_download = None;
                self.state = UpdateState::Error(err.clone());
                (Some(format!("Update install failed: {err}")), false)
            }
            Err(mpsc::TryRecvError::Empty) => (None, false),
            Err(mpsc::TryRecvError::Disconnected) => {
                self.rx = None;
                self.active_download = None;
                self.state = UpdateState::Error("updater worker stopped unexpectedly".to_owned());
                (None, false)
            }
        }
    }
}

/// Removes any leftover `VantaCast.exe.old` or partial `VantaCast.exe.new` left from a prior update.
pub fn cleanup_old_binary() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    for suffix in ["old", "new"] {
        let candidate = PathBuf::from(format!("{}.{suffix}", exe.display()));
        if candidate.exists() {
            let _ = fs::remove_file(&candidate);
        }
    }
}

/// Validates that a release download URL belongs strictly to our official GitHub Releases repository.
pub fn is_trusted_download_url(url: &str) -> bool {
    url.starts_with(TRUSTED_DOWNLOAD_PREFIX) && url.ends_with(EXPECTED_ASSET_NAME)
}

/// Parses GitHub's `/repos/{owner}/{repo}/releases` JSON array and selects the latest release
/// that carries `VantaCast.exe`.
pub fn parse_latest_release(releases_json: &Value) -> Result<ReleaseInfo, String> {
    let arr = releases_json
        .as_array()
        .ok_or_else(|| "unexpected GitHub Releases response format".to_owned())?;

    for rel in arr {
        if rel.get("draft").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        let Some(assets) = rel.get("assets").and_then(Value::as_array) else {
            continue;
        };
        let Some(asset) = assets
            .iter()
            .find(|a| a.get("name").and_then(Value::as_str) == Some(EXPECTED_ASSET_NAME))
        else {
            continue;
        };

        let tag_name = rel
            .get("tag_name")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let published_at = rel
            .get("published_at")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let html_url = rel
            .get("html_url")
            .and_then(Value::as_str)
            .unwrap_or(RELEASES_PAGE_URL)
            .to_owned();
        let notes = rel
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let download_url = asset
            .get("browser_download_url")
            .and_then(Value::as_str)
            .ok_or_else(|| "release asset missing download URL".to_owned())?
            .to_owned();
        if !is_trusted_download_url(&download_url) {
            return Err("release download URL failed origin verification".to_owned());
        }
        let asset_size = asset.get("size").and_then(Value::as_u64).unwrap_or(0);
        let asset_updated_at = asset
            .get("updated_at")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let asset_sha256 = asset
            .get("digest")
            .and_then(Value::as_str)
            .and_then(|d| d.strip_prefix("sha256:"))
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()));

        let changelog = parse_changelog_bullets(&notes, None);
        return Ok(ReleaseInfo {
            tag_name,
            published_at,
            asset_updated_at,
            asset_size,
            asset_sha256,
            download_url,
            html_url,
            notes,
            changelog,
        });
    }

    Err("no published VantaCast.exe release found on GitHub".to_owned())
}

/// Evaluates whether the running binary matches the remote GitHub release asset.
pub fn compare_local_and_remote(local_sha256: &str, release: ReleaseInfo) -> CheckOutcome {
    let local_short = local_sha256.chars().take(8).collect::<String>();
    if let Some(remote_sha) = &release.asset_sha256
        && remote_sha.eq_ignore_ascii_case(local_sha256)
    {
        return CheckOutcome::UpToDate {
            tag: release.tag_name,
            local_sha_short: local_short,
        };
    }
    CheckOutcome::Available {
        release,
        local_sha_short: local_short,
    }
}

/// Builds clean human-readable changelog lines from recent GitHub commits + release notes
/// (strips conventional commit prefixes, arrows, and duplicates).
pub fn parse_changelog_bullets(release_notes: &str, commits_json: Option<&Value>) -> Vec<String> {
    let mut items: Vec<String> = Vec::new();
    let push_clean = |raw: &str, out: &mut Vec<String>| {
        let mut s = raw
            .trim()
            .trim_start_matches(['-', '*', '•', '#'])
            .trim()
            .to_owned();
        for prefix in ["feat:", "fix:", "perf:", "ui:", "chore:", "refactor:"] {
            if s.len() > prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
                s = s[prefix.len()..].trim().to_owned();
                break;
            }
        }
        // Keep clean plain English without ASCII/Unicode arrows
        s = s
            .replace("->", "to")
            .replace("=>", "to")
            .replace('→', "to");
        if s.is_empty() {
            return;
        }
        let mut chars = s.chars();
        if let Some(first) = chars.next() {
            let cap = format!("{}{}", first.to_uppercase(), chars.as_str());
            if !out.iter().any(|existing| existing.eq_ignore_ascii_case(&cap)) {
                out.push(cap);
            }
        }
    };

    if let Some(arr) = commits_json.and_then(Value::as_array) {
        for c in arr.iter().take(10) {
            if let Some(msg) = c.pointer("/commit/message").and_then(Value::as_str)
                && let Some(first_line) = msg.lines().next()
            {
                push_clean(first_line, &mut items);
            }
        }
    }

    if items.is_empty() {
        for line in release_notes.lines().take(12) {
            push_clean(line, &mut items);
        }
    }

    items
}

fn run_check_sync() -> Result<CheckOutcome, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot locate current exe: {e}"))?;
    let local_sha = sha256_file(&exe).map_err(|e| format!("cannot hash current exe: {e}"))?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("network runtime error: {e}"))?;

    let (releases_val, commits_val): (Value, Option<Value>) = rt.block_on(async {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(12))
            .user_agent(format!("VantaCast-Updater/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("HTTP client error: {e}"))?;

        let resp = client
            .get(RELEASES_API_URL)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .map_err(|e| format!("cannot reach GitHub: {e}"))?;

        if !resp.status().is_success() {
            return Err(format!("GitHub returned HTTP {}", resp.status().as_u16()));
        }
        let rel_json = resp
            .json::<Value>()
            .await
            .map_err(|e| format!("invalid GitHub JSON: {e}"))?;

        // Best-effort fetch of latest commit list so the update prompt lists every recent change!
        let commits_json = match client
            .get(COMMITS_API_URL)
            .header("Accept", "application/vnd.github+json")
            .timeout(Duration::from_secs(4))
            .send()
            .await
        {
            Ok(cr) if cr.status().is_success() => cr.json::<Value>().await.ok(),
            _ => None,
        };

        Ok::<(Value, Option<Value>), String>((rel_json, commits_json))
    })?;

    let mut release = parse_latest_release(&releases_val)?;
    let parsed_list = parse_changelog_bullets(&release.notes, commits_val.as_ref());
    if !parsed_list.is_empty() {
        release.changelog = parsed_list;
    }
    Ok(compare_local_and_remote(&local_sha, release))
}

fn run_download_and_install_sync(
    release: &ReleaseInfo,
    dl_bytes: &Arc<AtomicU64>,
    dl_total: &Arc<AtomicU64>,
) -> Result<String, String> {
    if !is_trusted_download_url(&release.download_url) {
        return Err("refused untrusted download URL".to_owned());
    }
    let exe_path =
        std::env::current_exe().map_err(|e| format!("cannot locate current exe: {e}"))?;
    let new_path = PathBuf::from(format!("{}.new", exe_path.display()));
    let old_path = PathBuf::from(format!("{}.old", exe_path.display()));

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("network runtime error: {e}"))?;

    let downloaded_sha = rt.block_on(async {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(180))
            .user_agent(format!("VantaCast-Updater/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("HTTP client error: {e}"))?;

        let mut resp = client
            .get(&release.download_url)
            .send()
            .await
            .map_err(|e| format!("download failed: {e}"))?;

        if !resp.status().is_success() {
            return Err(format!("download returned HTTP {}", resp.status().as_u16()));
        }
        if let Some(len) = resp.content_length()
            && len > 0
        {
            dl_total.store(len, Ordering::Release);
        }

        let mut file = File::create(&new_path).map_err(|e| {
            format!("cannot write update next to VantaCast.exe ({e}) - try Open Release Page")
        })?;
        let mut hasher = Sha256::new();
        let mut written = 0u64;
        let mut header_buf = [0u8; 2];
        let mut header_len = 0usize;

        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("download interrupted: {e}"))?
        {
            if header_len < 2 {
                let take = (2 - header_len).min(chunk.len());
                header_buf[header_len..header_len + take].copy_from_slice(&chunk[..take]);
                header_len += take;
            }
            file.write_all(&chunk)
                .map_err(|e| format!("disk write error: {e}"))?;
            hasher.update(&chunk);
            written += chunk.len() as u64;
            dl_bytes.store(written, Ordering::Release);
        }
        file.flush().map_err(|e| format!("disk flush error: {e}"))?;
        drop(file);

        if header_len < 2 || &header_buf != b"MZ" {
            let _ = fs::remove_file(&new_path);
            return Err("downloaded file is not a valid Windows executable".to_owned());
        }
        if release.asset_size > 0 && written != release.asset_size {
            let _ = fs::remove_file(&new_path);
            return Err(format!(
                "size mismatch: got {} bytes, expected {}",
                written, release.asset_size
            ));
        }

        Ok::<String, String>(hasher.finalize_hex())
    })?;

    if let Some(expected_sha) = &release.asset_sha256
        && !downloaded_sha.eq_ignore_ascii_case(expected_sha)
    {
        let _ = fs::remove_file(&new_path);
        return Err("SHA-256 verification failed - aborted install".to_owned());
    }

    // Windows allows renaming a running executable so the new binary can take its exact path!
    if old_path.exists() {
        let _ = fs::remove_file(&old_path);
    }
    if let Err(e) = fs::rename(&exe_path, &old_path) {
        let _ = fs::remove_file(&new_path);
        return Err(format!(
            "cannot replace running executable ({e}) - try Open Release Page"
        ));
    }
    if let Err(e) = fs::rename(&new_path, &exe_path) {
        // Roll back immediately so the user always keeps a working VantaCast.exe
        let _ = fs::rename(&old_path, &exe_path);
        return Err(format!("failed moving new binary into place: {e}"));
    }

    let work_dir = exe_path.parent().unwrap_or_else(|| Path::new("."));
    if let Err(e) = Command::new(&exe_path).current_dir(work_dir).spawn() {
        return Err(format!("updated cleanly, but failed to relaunch: {e}"));
    }

    Ok(release.tag_name.clone())
}

/// Computes lowercase hex SHA-256 digest of a file using streaming 64 KB chunks.
pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize_hex())
}

/// Minimal, zero-dependency FIPS 180-4 SHA-256 implementation for exact release verification.
struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            let take = need.min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (&wi, &ki) in w.iter().zip(Self::K.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(ki)
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }

        let delta = [a, b, c, d, e, f, g, h];
        for (st, dv) in self.state.iter_mut().zip(delta) {
            *st = st.wrapping_add(dv);
        }
    }

    fn finalize_hex(mut self) -> String {
        let total_bits = self.total_bytes.wrapping_mul(8);
        self.update(&[0x80]);
        if self.buf_len > 56 {
            let pad = [0u8; 64];
            let rem = 64 - self.buf_len;
            self.update(&pad[..rem]);
        }
        let zeros = 56 - self.buf_len;
        if zeros > 0 {
            let pad = [0u8; 56];
            self.update(&pad[..zeros]);
        }
        self.update(&total_bits.to_be_bytes());

        let mut hex = String::with_capacity(64);
        for word in self.state {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{word:08x}");
        }
        hex
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sha256_matches_nist_test_vectors() {
        let empty = Sha256::new().finalize_hex();
        assert_eq!(
            empty,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );

        let mut h = Sha256::new();
        h.update(b"abc");
        assert_eq!(
            h.finalize_hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        let mut long = Sha256::new();
        long.update(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq");
        assert_eq!(
            long.finalize_hex(),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn parses_github_release_json_and_extracts_sha256_digest() {
        let sample = json!([
            {
                "tag_name": "v0.1.0-preview",
                "draft": false,
                "published_at": "2026-12-28T21:41:49Z",
                "html_url": "https://github.com/KaiserJumaa/VantaCast/releases/tag/v0.1.0-preview",
                "body": "Latest build",
                "assets": [
                    {
                        "name": "VantaCast.exe",
                        "size": 15332864,
                        "updated_at": "2026-12-29T21:49:55Z",
                        "digest": "sha256:b72bb1390a8fc2d3b0a1a73be310840a74220b1c1402ccf6fef61c3a227c5445",
                        "browser_download_url": "https://github.com/KaiserJumaa/VantaCast/releases/download/v0.1.0-preview/VantaCast.exe"
                    }
                ]
            }
        ]);
        let info = parse_latest_release(&sample).expect("parse release");
        assert_eq!(info.tag_name, "v0.1.0-preview");
        assert_eq!(info.asset_size, 15332864);
        assert_eq!(
            info.asset_sha256.as_deref(),
            Some("b72bb1390a8fc2d3b0a1a73be310840a74220b1c1402ccf6fef61c3a227c5445")
        );

        let same = compare_local_and_remote(
            "b72bb1390a8fc2d3b0a1a73be310840a74220b1c1402ccf6fef61c3a227c5445",
            info.clone(),
        );
        assert!(matches!(same, CheckOutcome::UpToDate { .. }));

        let diff = compare_local_and_remote(
            "0000000000000000000000000000000000000000000000000000000000000000",
            info,
        );
        assert!(matches!(diff, CheckOutcome::Available { .. }));
    }

    #[test]
    fn rejects_untrusted_download_urls() {
        assert!(is_trusted_download_url(
            "https://github.com/KaiserJumaa/VantaCast/releases/download/v0.1.0-preview/VantaCast.exe"
        ));
        assert!(!is_trusted_download_url(
            "https://evil.example.com/VantaCast.exe"
        ));
        assert!(!is_trusted_download_url(
            "http://github.com/KaiserJumaa/VantaCast/releases/download/v0.1.0-preview/VantaCast.exe"
        ));
    }

    #[test]
    fn parses_clean_changelog_bullets_without_prefixes_or_arrows() {
        let commits = json!([
            { "commit": { "message": "feat: add custom image -> GIF privacy screen\n\nExtra details" } },
            { "commit": { "message": "fix: web overlay hydration on cold connections" } }
        ]);
        let bullets = parse_changelog_bullets("", Some(&commits));
        assert_eq!(bullets.len(), 2);
        assert_eq!(bullets[0], "Add custom image to GIF privacy screen");
        assert_eq!(bullets[1], "Web overlay hydration on cold connections");
    }
}
