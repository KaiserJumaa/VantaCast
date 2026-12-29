//! Critically/lightly-damped spring motion primitives and Windows reduced-motion detection.
//!
//! Adapted from `21ar/open-ui` Apple & studio interaction patterns:
//! - Apple `1590755623` (iOS Mic Options Visualiser: sliding high-contrast active capsule)
//! - Apple `1304148941` (AirPods Pro Noise Control Slider: elastic rejection bounce + bottom tooltip)
//! - Apple `1501999678` (Widget Resizing: anchored direct-manipulation corner grips + Esc cancel)
//! - Apple `1683741663` (Setup Sheet: critically damped modal sheet reveal & focus restoration)

/// Tuning parameters for a 1D damped harmonic spring.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpringConfig {
    pub stiffness: f32,
    pub damping: f32,
    pub position_eps: f32,
    pub velocity_eps: f32,
}

impl SpringConfig {
    /// Crisp studio spring for segmented pill glides and aspect morphs (~180-220ms settle, minimal overshoot).
    pub const fn snappy() -> Self {
        Self {
            stiffness: 360.0,
            damping: 36.0,
            position_eps: 0.001,
            velocity_eps: 0.005,
        }
    }

    /// Critically damped spring for anchored modal sheets (~180ms settle, zero overshoot).
    pub const fn sheet() -> Self {
        Self {
            stiffness: 400.0,
            damping: 40.0,
            position_eps: 0.001,
            velocity_eps: 0.005,
        }
    }

    /// Elastic rejection bounce spring (Apple `1304148941`) for locked/unavailable actions.
    pub const fn bounce() -> Self {
        Self {
            stiffness: 520.0,
            damping: 20.0,
            position_eps: 0.002,
            velocity_eps: 0.01,
        }
    }
}

/// 1D spring state that settles cleanly, supports mid-flight target reversals,
/// and snaps immediately with zero overshoot when `reduced_motion` is enabled.
#[derive(Debug, Clone, Copy)]
pub struct Spring1D {
    pub value: f32,
    pub target: f32,
    pub velocity: f32,
    pub config: SpringConfig,
}

impl Spring1D {
    pub const fn new(initial: f32, config: SpringConfig) -> Self {
        Self {
            value: initial,
            target: initial,
            velocity: 0.0,
            config,
        }
    }

    pub fn set_target(&mut self, target: f32, reduced_motion: bool) {
        self.target = target;
        if reduced_motion {
            self.value = target;
            self.velocity = 0.0;
        }
    }

    /// Injects an elastic velocity impulse around `target` (e.g. Apple `1304148941` locked-action bounce).
    /// Completely disabled when `reduced_motion` is active so zero oscillation occurs.
    pub fn kick(&mut self, impulse: f32, reduced_motion: bool) {
        if reduced_motion {
            self.value = self.target;
            self.velocity = 0.0;
        } else {
            self.velocity = impulse;
        }
    }

    pub fn is_settled(&self) -> bool {
        (self.value - self.target).abs() <= self.config.position_eps
            && self.velocity.abs() <= self.config.velocity_eps
    }

    /// Advances the spring by `dt_secs` (clamped for stability). Returns `true` if still moving.
    pub fn step(&mut self, dt_secs: f32, reduced_motion: bool) -> bool {
        if reduced_motion {
            self.value = self.target;
            self.velocity = 0.0;
            return false;
        }
        if self.is_settled() {
            self.value = self.target;
            self.velocity = 0.0;
            return false;
        }

        // Sub-step large frame gaps so the semi-implicit Euler integrator never blows up.
        let total_dt = dt_secs.clamp(0.0, 0.05);
        let substeps = ((total_dt / 0.008).ceil() as usize).clamp(1, 8);
        let h = total_dt / substeps as f32;

        for _ in 0..substeps {
            let disp = self.value - self.target;
            let accel = -self.config.stiffness * disp - self.config.damping * self.velocity;
            self.velocity += accel * h;
            self.value += self.velocity * h;
        }

        if self.is_settled() {
            self.value = self.target;
            self.velocity = 0.0;
            false
        } else {
            true
        }
    }
}

/// Queries Windows' native "Animation effects" preference (`SPI_GETCLIENTAREAANIMATION`).
/// Returns `true` when the user has disabled client-area animations in Windows Settings.
pub fn os_prefers_reduced_motion() -> bool {
    use std::ffi::c_void;
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    };

    let mut animations_enabled: i32 = 1;
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&mut animations_enabled as *mut i32).cast::<c_void>()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    if ok.is_ok() {
        animations_enabled == 0
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snappy_spring_settles_cleanly_to_target() {
        let mut s = Spring1D::new(0.0, SpringConfig::snappy());
        s.set_target(1.0, false);

        for _ in 0..60 {
            s.step(1.0 / 60.0, false);
        }
        assert!(s.is_settled(), "expected settled, got val={} vel={}", s.value, s.velocity);
        assert!((s.value - 1.0).abs() < 0.001);
    }

    #[test]
    fn spring_handles_midpoint_reversal_without_explosion() {
        let mut s = Spring1D::new(0.0, SpringConfig::snappy());
        s.set_target(1.0, false);

        // Advance partway through the transition
        for _ in 0..4 {
            s.step(1.0 / 60.0, false);
        }
        assert!(s.value > 0.05 && s.value < 0.95, "mid-flight value={}", s.value);

        // Reverse halfway through movement
        s.set_target(0.0, false);
        let mut max_abs = 0.0f32;
        for _ in 0..90 {
            s.step(1.0 / 60.0, false);
            assert!(s.value.is_finite());
            max_abs = max_abs.max(s.value.abs());
        }
        assert!(s.is_settled());
        assert!((s.value - 0.0).abs() < 0.001);
        assert!(max_abs < 1.15, "reversal should stay tightly bounded, got max={max_abs}");
    }

    #[test]
    fn reduced_motion_snaps_immediately_with_zero_overshoot() {
        let mut s = Spring1D::new(0.0, SpringConfig::sheet());
        s.set_target(1.0, true);
        assert!(s.is_settled());
        assert_eq!(s.value, 1.0);
        assert_eq!(s.velocity, 0.0);

        // Also test stepping with reduced_motion=true after a non-reduced set_target
        s.set_target(0.0, false);
        let moving = s.step(1.0 / 60.0, true);
        assert!(!moving);
        assert_eq!(s.value, 0.0);
        assert_eq!(s.velocity, 0.0);
    }

    #[test]
    fn sheet_spring_has_no_overshoot_when_opening() {
        let mut s = Spring1D::new(0.0, SpringConfig::sheet());
        s.set_target(1.0, false);
        let mut max_val = 0.0f32;
        for _ in 0..60 {
            s.step(1.0 / 60.0, false);
            max_val = max_val.max(s.value);
        }
        assert!(max_val <= 1.005, "sheet spring should not noticeably overshoot, got {max_val}");
        assert!(s.is_settled());
    }

    #[test]
    fn large_frame_dt_spike_stays_finite_and_bounded() {
        let mut s = Spring1D::new(16.0 / 9.0, SpringConfig::snappy());
        s.set_target(9.0 / 16.0, false);
        s.step(2.5, false);
        assert!(s.value.is_finite());
        assert!((0.4..=2.0).contains(&s.value), "got {}", s.value);
    }

    #[test]
    fn bounce_spring_kicks_and_settles_back_to_zero_and_respects_reduced_motion() {
        let mut s = Spring1D::new(0.0, SpringConfig::bounce());
        s.kick(16.0, false);
        let mut peak = 0.0f32;
        for _ in 0..90 {
            s.step(1.0 / 60.0, false);
            peak = peak.max(s.value.abs());
        }
        assert!(peak > 0.25, "expected visible elastic bounce, got peak={peak}");
        assert!(s.is_settled());
        assert!(s.value.abs() < 0.005);

        let mut rm = Spring1D::new(0.0, SpringConfig::bounce());
        rm.kick(16.0, true);
        assert!(rm.is_settled());
        assert_eq!(rm.value, 0.0);
        assert_eq!(rm.velocity, 0.0);
    }
}
