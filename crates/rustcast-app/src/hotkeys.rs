//! Zero-CPU-idle Windows global hotkeys (`RegisterHotKey`) and live process RAM telemetry.
//!
//! Works even when tabbed into fullscreen games (Valorant, CS2, Apex) because the dedicated
//! message-loop thread sleeps inside the Windows kernel (`GetMessageW`) until a hotkey fires.

use std::mem::size_of;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetCurrentThread, GetCurrentThreadId,
    SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_NORMAL,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, MSG, PostThreadMessageW, WM_HOTKEY,
    WM_QUIT,
};

/// Studio actions triggered globally from any game or desktop window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    SwitchScene(usize),
    ToggleMicMute,
    ToggleRecording,
    SaveLast30sClip,
    ToggleGamingMode,
}

impl HotkeyAction {
    pub fn from_id(id: i32) -> Option<Self> {
        match id {
            1 => Some(Self::SwitchScene(0)),
            2 => Some(Self::SwitchScene(1)),
            3 => Some(Self::SwitchScene(2)),
            4 => Some(Self::SwitchScene(3)),
            10 => Some(Self::ToggleMicMute),
            11 => Some(Self::ToggleRecording),
            12 => Some(Self::SaveLast30sClip),
            13 => Some(Self::ToggleGamingMode),
            _ => None,
        }
    }
}

/// Human-readable table of default global hotkeys displayed in Settings.
pub const HOTKEY_BINDINGS: &[(&str, &str)] = &[
    ("Ctrl + Shift + F1..F4", "Switch Scenes 1 – 4"),
    ("Ctrl + Shift + M", "Mute / Unmute Microphone"),
    ("Ctrl + Shift + R", "Start / Stop Recording"),
    ("Ctrl + Shift + S", "Save Last 30s Clip"),
    ("Ctrl + Shift + G", "Toggle Gaming Mode (0% UI GPU)"),
    ("Alt + Z / Ctrl + Z", "Undo Last Studio Change"),
    ("Alt + Shift + Z / Ctrl + Y", "Redo Studio Change"),
];

/// Background global hotkey listener using native Win32 `RegisterHotKey`.
pub struct GlobalHotkeyListener {
    rx: Receiver<HotkeyAction>,
    enabled: Arc<AtomicBool>,
    thread_id: Arc<AtomicU32>,
    handle: Option<JoinHandle<()>>,
}

impl GlobalHotkeyListener {
    pub fn start_with_wake(
        initially_enabled: bool,
        on_hotkey: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let enabled = Arc::new(AtomicBool::new(initially_enabled));
        let thread_id = Arc::new(AtomicU32::new(0));

        let enabled_bg = Arc::clone(&enabled);
        let tid_bg = Arc::clone(&thread_id);

        let handle = thread::Builder::new()
            .name("rustcast-global-hotkeys".to_owned())
            .spawn(move || {
                unsafe {
                    let tid = GetCurrentThreadId();
                    tid_bg.store(tid, Ordering::Release);

                    let mods: HOT_KEY_MODIFIERS = MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT;
                    let bindings: [(i32, u32); 8] = [
                        (1, 0x70), // VK_F1
                        (2, 0x71), // VK_F2
                        (3, 0x72), // VK_F3
                        (4, 0x73), // VK_F4
                        (10, b'M' as u32),
                        (11, b'R' as u32),
                        (12, b'S' as u32),
                        (13, b'G' as u32),
                    ];

                    for &(id, vk) in &bindings {
                        let _ = RegisterHotKey(None, id, mods, vk);
                    }

                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                        if msg.message == WM_HOTKEY
                            && enabled_bg.load(Ordering::Relaxed)
                            && let Some(action) = HotkeyAction::from_id(msg.wParam.0 as i32)
                        {
                            let _ = tx.send(action);
                            if let Some(wake) = &on_hotkey {
                                wake();
                            }
                        }
                    }

                    for &(id, _) in &bindings {
                        let _ = UnregisterHotKey(None, id);
                    }
                }
            })
            .ok();

        Self {
            rx,
            enabled,
            thread_id,
            handle,
        }
    }

    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Relaxed);
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn drain_actions(&self) -> Vec<HotkeyAction> {
        let mut out = Vec::new();
        while let Ok(act) = self.rx.try_recv() {
            out.push(act);
        }
        out
    }
}

impl Drop for GlobalHotkeyListener {
    fn drop(&mut self) {
        let tid = self.thread_id.load(Ordering::Acquire);
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(
                    tid,
                    WM_QUIT,
                    windows::Win32::Foundation::WPARAM(0),
                    windows::Win32::Foundation::LPARAM(0),
                );
            }
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Returns `true` if a window owned by the current VantaCast process is currently in the foreground.
/// Ultra-fast (~1 microsecond) Win32 check used by Auto-Game-Focus mode to pause UI preview rendering
/// automatically whenever the user tabs into a fullscreen/borderless game on 1 monitor.
pub fn is_current_process_foreground() -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return false;
        }
        let mut fg_pid = 0u32;
        let _ = GetWindowThreadProcessId(fg, Some(&mut fg_pid));
        fg_pid == GetCurrentProcessId()
    }
}

/// Lowers or restores the calling UI thread's Win32 scheduler priority so fullscreen games
/// (Valorant, CS2, Apex) and Windows raw mouse/keyboard dispatch always preempt background UI ticks.
pub fn set_current_thread_below_normal(below_normal: bool) {
    unsafe {
        let prio = if below_normal {
            THREAD_PRIORITY_BELOW_NORMAL
        } else {
            THREAD_PRIORITY_NORMAL
        };
        let _ = SetThreadPriority(GetCurrentThread(), prio);
    }
}

/// Returns current process Working Set RAM usage in megabytes (zero heap allocations).
pub fn current_process_ram_mb() -> f32 {
    unsafe {
        let mut counters = PROCESS_MEMORY_COUNTERS {
            cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            ..Default::default()
        };
        if GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut counters,
            size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        )
        .is_ok()
        {
            return counters.WorkingSetSize as f32 / (1024.0 * 1024.0);
        }
    }
    0.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_hotkey_ids_to_expected_studio_actions() {
        assert_eq!(HotkeyAction::from_id(1), Some(HotkeyAction::SwitchScene(0)));
        assert_eq!(HotkeyAction::from_id(4), Some(HotkeyAction::SwitchScene(3)));
        assert_eq!(HotkeyAction::from_id(10), Some(HotkeyAction::ToggleMicMute));
        assert_eq!(HotkeyAction::from_id(11), Some(HotkeyAction::ToggleRecording));
        assert_eq!(HotkeyAction::from_id(12), Some(HotkeyAction::SaveLast30sClip));
        assert_eq!(HotkeyAction::from_id(13), Some(HotkeyAction::ToggleGamingMode));
        assert_eq!(HotkeyAction::from_id(999), None);
    }

    #[test]
    fn reports_positive_current_process_ram_mb() {
        let mb = current_process_ram_mb();
        assert!(mb > 1.0 && mb < 4096.0, "unexpected RAM MB: {mb}");
    }
}
