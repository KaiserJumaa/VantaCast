//! Scene, dual-canvas output presets, aspect-safe UV framing/crop, and normalized GPU transform models.

use serde::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}

fn default_text_font_size() -> u32 {
    52
}

fn default_text_color() -> [u8; 3] {
    [248, 248, 252]
}

fn default_zoom() -> f32 {
    1.0
}

fn default_pan() -> f32 {
    0.5
}

/// Output canvas aspect/resolution preset (legacy single-canvas selector kept for config compat).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CanvasPreset {
    Landscape16x9,
    Vertical9x16,
}

impl CanvasPreset {
    pub fn dimensions(self) -> [u32; 2] {
        match self {
            Self::Landscape16x9 => [1920, 1080],
            Self::Vertical9x16 => [1080, 1920],
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Landscape16x9 => "16:9",
            Self::Vertical9x16 => "9:16",
        }
    }
}

/// Which independent broadcast canvas a stream target or editor action targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum CanvasTarget {
    /// 16:9 Landscape canvas (Twitch, YouTube, Kick).
    #[default]
    Landscape,
    /// 9:16 Vertical canvas (TikTok Live, Shorts, Reels).
    Vertical,
}

impl CanvasTarget {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Landscape => "16:9 Landscape",
            Self::Vertical => "9:16 Vertical",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Landscape => "16:9",
            Self::Vertical => "9:16",
        }
    }
}

/// Selectable output resolutions for the main Landscape (Twitch / YouTube / Kick) canvas.
/// Supports standard 16:9 stream resolutions, native 4:3 (`1440x1080`), or ANY custom even `W x H`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum LandscapeResolution {
    P1440,
    #[default]
    P1080,
    P936,
    P900,
    P720,
    P1440x1080,
    Custom {
        width: u32,
        height: u32,
    },
}

impl LandscapeResolution {
    /// Creates a validated, H.264/NV12/GPU-compute-safe resolution (width multiple of 4, height even).
    pub const fn custom(width: u32, height: u32) -> Self {
        let w = if width < 640 {
            640
        } else if width > 3840 {
            3840
        } else {
            width
        } & !3;
        let h = if height < 360 {
            360
        } else if height > 2160 {
            2160
        } else {
            height
        } & !1;
        match (w, h) {
            (2560, 1440) => Self::P1440,
            (1920, 1080) => Self::P1080,
            (1664, 936) => Self::P936,
            (1600, 900) => Self::P900,
            (1280, 720) => Self::P720,
            (1440, 1080) => Self::P1440x1080,
            _ => Self::Custom {
                width: w,
                height: h,
            },
        }
    }

    pub const fn dimensions(self) -> [u32; 2] {
        match self {
            Self::P1440 => [2560, 1440],
            Self::P1080 => [1920, 1080],
            Self::P936 => [1664, 936],
            Self::P900 => [1600, 900],
            Self::P720 => [1280, 720],
            Self::P1440x1080 => [1440, 1080],
            Self::Custom { width, height } => [
                (if width < 640 {
                    640
                } else if width > 3840 {
                    3840
                } else {
                    width
                }) & !3,
                (if height < 360 {
                    360
                } else if height > 2160 {
                    2160
                } else {
                    height
                }) & !1,
            ],
        }
    }

    pub fn short_label(self) -> String {
        match self {
            Self::P1440 => "1440p".to_owned(),
            Self::P1080 => "1080p".to_owned(),
            Self::P936 => "936p".to_owned(),
            Self::P900 => "900p".to_owned(),
            Self::P720 => "720p".to_owned(),
            Self::P1440x1080 => "1440x1080".to_owned(),
            Self::Custom { .. } => {
                let [w, h] = self.dimensions();
                format!("{w}x{h}")
            }
        }
    }

    pub fn aspect(self) -> f32 {
        let [w, h] = self.dimensions();
        (w as f32) / (h.max(1) as f32)
    }
}

/// Selectable output resolutions for the 9:16 Vertical (TikTok) canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum VerticalResolution {
    #[default]
    P1080,
    P720,
}

impl VerticalResolution {
    pub const ALL: [Self; 2] = [Self::P1080, Self::P720];

    pub const fn dimensions(self) -> [u32; 2] {
        match self {
            Self::P1080 => [1080, 1920],
            Self::P720 => [720, 1280],
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::P1080 => "1080p",
            Self::P720 => "720p",
        }
    }

    pub const fn index(self) -> usize {
        match self {
            Self::P1080 => 0,
            Self::P720 => 1,
        }
    }

    pub const fn from_index(idx: usize) -> Self {
        match idx {
            1 => Self::P720,
            _ => Self::P1080,
        }
    }
}

/// How a textured source maps inside its layer box on the canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum LayerFitMode {
    /// Preserves true 1:1 pixel aspect ratio and fills the layer box cleanly (crops excess, zero squishing).
    #[default]
    Cover,
    /// Preserves true 1:1 pixel aspect ratio and fits the entire source inside the layer box (transparent letterbox).
    Contain,
    /// Stretches source UVs directly to fill the layer box.
    Stretch,
}

impl LayerFitMode {
    pub const fn index(self) -> usize {
        match self {
            Self::Cover => 0,
            Self::Contain => 1,
            Self::Stretch => 2,
        }
    }

    pub const fn from_index(idx: usize) -> Self {
        match idx {
            1 => Self::Contain,
            2 => Self::Stretch,
            _ => Self::Cover,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Cover => "Fill (Crop)",
            Self::Contain => "Fit (Full)",
            Self::Stretch => "Stretch",
        }
    }
}

/// Normalized `[0.0..1.0]` rectangle, framing, crop, and visual properties on a compositing canvas.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LayerTransform {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub opacity: f32,
    pub corner_radius: f32,
    #[serde(default)]
    pub fit_mode: LayerFitMode,
    #[serde(default = "default_zoom")]
    pub zoom: f32,
    #[serde(default = "default_pan")]
    pub pan_x: f32,
    #[serde(default = "default_pan")]
    pub pan_y: f32,
    #[serde(default)]
    pub crop_left: f32,
    #[serde(default)]
    pub crop_right: f32,
    #[serde(default)]
    pub crop_top: f32,
    #[serde(default)]
    pub crop_bottom: f32,
}

impl LayerTransform {
    pub fn fullscreen() -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            width: 1.0,
            height: 1.0,
            opacity: 1.0,
            corner_radius: 0.0,
            fit_mode: LayerFitMode::Cover,
            zoom: 1.0,
            pan_x: 0.5,
            pan_y: 0.5,
            crop_left: 0.0,
            crop_right: 0.0,
            crop_top: 0.0,
            crop_bottom: 0.0,
        }
    }

    /// Fullscreen stretched framing for 16:9 Landscape gameplay capture so 4:3 stretched
    /// resolutions (e.g. Valorant `1440x1080` -> `1920x1080`) fill edge-to-edge with zero
    /// top, bottom, or side cropping.
    pub fn fullscreen_stretch() -> Self {
        Self {
            fit_mode: LayerFitMode::Stretch,
            ..Self::fullscreen()
        }
    }

    pub fn from_box(
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        opacity: f32,
        corner_radius: f32,
    ) -> Self {
        Self {
            x,
            y,
            width,
            height,
            opacity,
            corner_radius,
            fit_mode: LayerFitMode::Cover,
            zoom: 1.0,
            pan_x: 0.5,
            pan_y: 0.5,
            crop_left: 0.0,
            crop_right: 0.0,
            crop_top: 0.0,
            crop_bottom: 0.0,
        }
    }

    pub fn reset_framing(&mut self) {
        self.fit_mode = LayerFitMode::Cover;
        self.zoom = 1.0;
        self.pan_x = 0.5;
        self.pan_y = 0.5;
        self.crop_left = 0.0;
        self.crop_right = 0.0;
        self.crop_top = 0.0;
        self.crop_bottom = 0.0;
    }

    pub fn contains_point(&self, nx: f32, ny: f32) -> bool {
        nx >= self.x && nx <= self.x + self.width && ny >= self.y && ny <= self.y + self.height
    }

    pub fn translate(&mut self, dx: f32, dy: f32) {
        self.x = (self.x + dx).clamp(-0.9, 0.95);
        self.y = (self.y + dy).clamp(-0.9, 0.95);
    }

    pub fn clamp_valid(&mut self) {
        self.width = self.width.clamp(0.05, 2.0);
        self.height = self.height.clamp(0.05, 2.0);
        self.opacity = self.opacity.clamp(0.0, 1.0);
        self.corner_radius = self.corner_radius.clamp(0.0, 0.5);
        self.zoom = self.zoom.clamp(1.0, 3.0);
        self.pan_x = self.pan_x.clamp(0.0, 1.0);
        self.pan_y = self.pan_y.clamp(0.0, 1.0);
        self.crop_left = self.crop_left.clamp(0.0, 0.45);
        self.crop_right = self.crop_right.clamp(0.0, 0.45);
        self.crop_top = self.crop_top.clamp(0.0, 0.45);
        self.crop_bottom = self.crop_bottom.clamp(0.0, 0.45);
    }

    /// Computes `[u0, v0, u_scale, v_scale]` mapping layer quad UV `[0..1]` into source texture UV,
    /// preserving true 1:1 pixel aspect ratio in `Cover` and `Contain` modes with crop, zoom, and pan.
    ///
    /// For `Contain` (letterbox), returned UVs may extend outside `[0, 1]` at the margins; the
    /// fragment shader clips outside the cropped region cleanly to transparent alpha.
    pub fn compute_uv_rect(&self, tex_size: [u32; 2], dest_px: [f32; 2]) -> ([f32; 4], [f32; 4]) {
        let cl = self.crop_left.clamp(0.0, 0.45);
        let cr = self.crop_right.clamp(0.0, 0.45);
        let ct = self.crop_top.clamp(0.0, 0.45);
        let cb = self.crop_bottom.clamp(0.0, 0.45);

        let crop_w = (1.0 - cl - cr).max(0.05);
        let crop_h = (1.0 - ct - cb).max(0.05);
        let clip_bounds = [cl, ct, (cl + crop_w).min(1.0), (ct + crop_h).min(1.0)];

        let tw = (tex_size[0].max(1) as f32) * crop_w;
        let th = (tex_size[1].max(1) as f32) * crop_h;
        let dw = dest_px[0].max(1.0);
        let dh = dest_px[1].max(1.0);

        let src_aspect = tw / th;
        let dst_aspect = dw / dh;
        let zoom = self.zoom.clamp(1.0, 3.0);
        let pan_x = self.pan_x.clamp(0.0, 1.0);
        let pan_y = self.pan_y.clamp(0.0, 1.0);

        let (base_u_span, base_v_span) = match self.fit_mode {
            LayerFitMode::Stretch => (crop_w, crop_h),
            LayerFitMode::Cover => {
                if src_aspect > dst_aspect {
                    // Source is wider than box (e.g. 16:9 screen in 9:16 TikTok box): crop horizontally
                    (crop_w * (dst_aspect / src_aspect), crop_h)
                } else {
                    // Source is taller than box: crop vertically
                    (crop_w, crop_h * (src_aspect / dst_aspect))
                }
            }
            LayerFitMode::Contain => {
                if src_aspect > dst_aspect {
                    // Source is wider than box: letterbox top/bottom
                    (crop_w, crop_h * (src_aspect / dst_aspect))
                } else {
                    // Source is taller than box: pillarbox left/right
                    (crop_w * (dst_aspect / src_aspect), crop_h)
                }
            }
        };

        let u_span = base_u_span / zoom;
        let v_span = base_v_span / zoom;

        // Position the sampled UV window inside `[cl, cl + crop_w]` using `pan_x` / `pan_y`
        let u0 = cl + (crop_w - u_span) * pan_x;
        let v0 = ct + (crop_h - v_span) * pan_y;

        ([u0, v0, u_span, v_span], clip_bounds)
    }
}

/// Source kind backing a composited layer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum LayerKind {
    DisplayCapture { monitor_index: usize },
    WindowCapture { hwnd: isize, title: String },
    ImageOverlay { path: String },
    TextOverlay {
        text: String,
        #[serde(default = "default_text_font_size")]
        font_size: u32,
        #[serde(default = "default_text_color")]
        color: [u8; 3],
        #[serde(default = "default_true")]
        shadow: bool,
        #[serde(default)]
        background_box: bool,
    },
    SolidColor { rgba: [f32; 4] },
    WebOverlay { url: String, width: u32, height: u32, refresh_secs: u32 },
}

/// A single composited visual layer inside a [`Scene`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Layer {
    pub id: u64,
    pub name: String,
    pub kind: LayerKind,
    /// Transform on the 16:9 Landscape canvas (Twitch / YouTube / Kick).
    pub transform: LayerTransform,
    /// Optional independent transform on the 9:16 Vertical canvas (TikTok).
    /// When `None`, derives a smart aspect-safe framing from `kind` and `transform`.
    #[serde(default)]
    pub vertical_transform: Option<LayerTransform>,
    pub visible: bool,
    /// Independent visibility toggle for the 9:16 Vertical (TikTok) canvas.
    #[serde(default = "default_true")]
    pub visible_vertical: bool,
    pub locked: bool,
}

impl Layer {
    /// Smart default framing on the 9:16 TikTok vertical canvas before custom edits are made.
    pub fn default_vertical_transform(&self) -> LayerTransform {
        match &self.kind {
            LayerKind::DisplayCapture { .. } | LayerKind::WindowCapture { .. } => {
                // Fullscreen aspect-safe Center Crop (Fill) so gameplay fills 9:16 with zero squishing
                LayerTransform::fullscreen()
            }
            LayerKind::WebOverlay { .. } => LayerTransform {
                x: 0.06,
                y: 0.04,
                width: 0.88,
                height: 0.14,
                fit_mode: LayerFitMode::Contain,
                ..LayerTransform::fullscreen()
            },
            LayerKind::ImageOverlay { .. } => LayerTransform {
                x: 0.62,
                y: 0.04,
                width: 0.34,
                height: 0.18,
                fit_mode: LayerFitMode::Contain,
                corner_radius: self.transform.corner_radius,
                opacity: self.transform.opacity,
                ..LayerTransform::fullscreen()
            },
            LayerKind::TextOverlay { .. } => LayerTransform {
                x: 0.08,
                y: 0.10,
                width: 0.84,
                height: 0.10,
                fit_mode: LayerFitMode::Contain,
                corner_radius: self.transform.corner_radius,
                opacity: self.transform.opacity,
                ..LayerTransform::fullscreen()
            },
            LayerKind::SolidColor { .. } => self.transform,
        }
    }

    pub fn transform_for(&self, target: CanvasTarget) -> LayerTransform {
        match target {
            CanvasTarget::Landscape => self.transform,
            CanvasTarget::Vertical => self
                .vertical_transform
                .unwrap_or_else(|| self.default_vertical_transform()),
        }
    }

    pub fn transform_mut_for(&mut self, target: CanvasTarget) -> &mut LayerTransform {
        match target {
            CanvasTarget::Landscape => &mut self.transform,
            CanvasTarget::Vertical => {
                if self.vertical_transform.is_none() {
                    self.vertical_transform = Some(self.default_vertical_transform());
                }
                self.vertical_transform.as_mut().expect("initialized above")
            }
        }
    }

    pub fn visible_for(&self, target: CanvasTarget) -> bool {
        match target {
            CanvasTarget::Landscape => self.visible,
            CanvasTarget::Vertical => self.visible_vertical,
        }
    }

    pub fn visible_mut_for(&mut self, target: CanvasTarget) -> &mut bool {
        match target {
            CanvasTarget::Landscape => &mut self.visible,
            CanvasTarget::Vertical => &mut self.visible_vertical,
        }
    }
}

/// An ordered stack of layers (index 0 = bottom/back, last index = top/front).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scene {
    pub id: u64,
    pub name: String,
    pub layers: Vec<Layer>,
}

impl Scene {
    /// Returns the index of the frontmost visible, unlocked layer containing `(nx, ny)` on `target`.
    pub fn topmost_draggable_layer_at_for(
        &self,
        nx: f32,
        ny: f32,
        target: CanvasTarget,
    ) -> Option<usize> {
        self.layers
            .iter()
            .enumerate()
            .rev()
            .find(|(_, layer)| {
                layer.visible_for(target)
                    && !layer.locked
                    && layer.transform_for(target).contains_point(nx, ny)
            })
            .map(|(idx, _)| idx)
    }

    /// Returns the index of the frontmost visible layer containing `(nx, ny)` on `target`.
    pub fn topmost_layer_at_for(&self, nx: f32, ny: f32, target: CanvasTarget) -> Option<usize> {
        self.layers
            .iter()
            .enumerate()
            .rev()
            .find(|(_, layer)| {
                layer.visible_for(target) && layer.transform_for(target).contains_point(nx, ny)
            })
            .map(|(idx, _)| idx)
    }

    /// Returns the index of the frontmost visible, unlocked layer containing normalized point `(nx, ny)` on Landscape.
    pub fn topmost_draggable_layer_at(&self, nx: f32, ny: f32) -> Option<usize> {
        self.topmost_draggable_layer_at_for(nx, ny, CanvasTarget::Landscape)
    }

    /// Returns the index of the frontmost visible layer containing normalized point `(nx, ny)` on Landscape.
    pub fn topmost_layer_at(&self, nx: f32, ny: f32) -> Option<usize> {
        self.topmost_layer_at_for(nx, ny, CanvasTarget::Landscape)
    }

    /// Moves a layer one step closer to the front (higher index). Returns the new index.
    pub fn move_layer_up(&mut self, idx: usize) -> Option<usize> {
        if idx + 1 >= self.layers.len() {
            return None;
        }
        self.layers.swap(idx, idx + 1);
        Some(idx + 1)
    }

    /// Moves a layer one step closer to the back (lower index). Returns the new index.
    pub fn move_layer_down(&mut self, idx: usize) -> Option<usize> {
        if idx == 0 || idx >= self.layers.len() {
            return None;
        }
        self.layers.swap(idx, idx - 1);
        Some(idx - 1)
    }

    /// Moves a layer directly to the front (topmost / last index). Returns the new index.
    pub fn move_layer_to_front(&mut self, idx: usize) -> Option<usize> {
        let last = self.layers.len().checked_sub(1)?;
        if idx >= last {
            return None;
        }
        let layer = self.layers.remove(idx);
        self.layers.push(layer);
        Some(last)
    }

    /// Moves a layer directly to the back (bottommost / index 0). Returns the new index.
    pub fn move_layer_to_back(&mut self, idx: usize) -> Option<usize> {
        if idx == 0 || idx >= self.layers.len() {
            return None;
        }
        let layer = self.layers.remove(idx);
        self.layers.insert(0, layer);
        Some(0)
    }

    /// Moves the layer at `from_idx` to `to_idx`, preserving relative order of all other layers.
    pub fn reorder_layer(&mut self, from_idx: usize, to_idx: usize) -> bool {
        let len = self.layers.len();
        if from_idx >= len || to_idx >= len || from_idx == to_idx {
            return false;
        }
        let layer = self.layers.remove(from_idx);
        self.layers.insert(to_idx, layer);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_scene() -> Scene {
        Scene {
            id: 1,
            name: "Main Gameplay".to_owned(),
            layers: vec![
                Layer {
                    id: 10,
                    name: "Display".to_owned(),
                    kind: LayerKind::DisplayCapture { monitor_index: 0 },
                    transform: LayerTransform::fullscreen(),
                    vertical_transform: None,
                    visible: true,
                    visible_vertical: true,
                    locked: false,
                },
                Layer {
                    id: 11,
                    name: "Overlay".to_owned(),
                    kind: LayerKind::SolidColor {
                        rgba: [0.1, 0.2, 0.3, 1.0],
                    },
                    transform: LayerTransform::from_box(0.65, 0.65, 0.30, 0.30, 1.0, 0.04),
                    vertical_transform: None,
                    visible: true,
                    visible_vertical: true,
                    locked: false,
                },
            ],
        }
    }

    #[test]
    fn canvas_presets_and_resolutions_return_expected_dimensions() {
        assert_eq!(CanvasPreset::Landscape16x9.dimensions(), [1920, 1080]);
        assert_eq!(CanvasPreset::Vertical9x16.dimensions(), [1080, 1920]);
        assert_eq!(LandscapeResolution::P1440.dimensions(), [2560, 1440]);
        assert_eq!(LandscapeResolution::P1080.dimensions(), [1920, 1080]);
        assert_eq!(LandscapeResolution::P936.dimensions(), [1664, 936]);
        assert_eq!(LandscapeResolution::P900.dimensions(), [1600, 900]);
        assert_eq!(LandscapeResolution::P720.dimensions(), [1280, 720]);
        assert_eq!(LandscapeResolution::P1440x1080.dimensions(), [1440, 1080]);
        assert_eq!(
            LandscapeResolution::custom(1537, 865).dimensions(),
            [1536, 864]
        );
        assert_eq!(
            LandscapeResolution::custom(1920, 1080),
            LandscapeResolution::P1080
        );
        assert_eq!(VerticalResolution::P1080.dimensions(), [1080, 1920]);
        assert_eq!(VerticalResolution::P720.dimensions(), [720, 1280]);

        // Stretch mode maps 1440x1080 cleanly across 1920x1080 with zero crop and zero black bars
        let mut t = LayerTransform::fullscreen();
        t.fit_mode = LayerFitMode::Stretch;
        let (uv, clip) = t.compute_uv_rect([1440, 1080], [1920.0, 1080.0]);
        assert_eq!(uv, [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(clip, [0.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn cover_mode_preserves_1_to_1_aspect_on_9_by_16_vertical_without_squishing() {
        let t = LayerTransform::fullscreen();
        let ([u0, v0, u_span, v_span], _clip) = t.compute_uv_rect([1920, 1080], [1080.0, 1920.0]);
        // Sampled pixel region on 1920x1080 must have exact 9:16 aspect ratio (607.5 x 1080)
        let sampled_px_w = u_span * 1920.0;
        let sampled_px_h = v_span * 1080.0;
        let sampled_aspect = sampled_px_w / sampled_px_h;
        let expected_aspect = 1080.0 / 1920.0;
        assert!(
            (sampled_aspect - expected_aspect).abs() < 0.001,
            "expected aspect {expected_aspect}, got {sampled_aspect}"
        );
        // Centered by default (pan_x = 0.5)
        assert!((u0 - (1.0 - u_span) * 0.5).abs() < 0.001);
        assert!(v0.abs() < 0.001);
    }

    #[test]
    fn contain_mode_shows_full_16_by_9_width_letterboxed_inside_9_by_16() {
        let mut t = LayerTransform::fullscreen();
        t.fit_mode = LayerFitMode::Contain;
        let ([u0, v0, u_span, v_span], clip) = t.compute_uv_rect([1920, 1080], [1080.0, 1920.0]);
        assert!((u0 - 0.0).abs() < 0.001);
        assert!((u_span - 1.0).abs() < 0.001);
        // v_span > 1.0 creates transparent top/bottom margins outside [0..1]
        assert!(v_span > 3.0 && v0 < -1.0);
        assert_eq!(clip, [0.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn vertical_and_landscape_transforms_customize_independently() {
        let mut scene = sample_scene();
        scene.layers[0].transform_mut_for(CanvasTarget::Vertical).pan_x = 0.2;
        scene.layers[0].transform_mut_for(CanvasTarget::Vertical).zoom = 1.5;
        // Landscape stays completely untouched!
        assert!((scene.layers[0].transform_for(CanvasTarget::Landscape).pan_x - 0.5).abs() < 1e-5);
        assert!((scene.layers[0].transform_for(CanvasTarget::Landscape).zoom - 1.0).abs() < 1e-5);
        assert!((scene.layers[0].transform_for(CanvasTarget::Vertical).pan_x - 0.2).abs() < 1e-5);
        assert!((scene.layers[0].transform_for(CanvasTarget::Vertical).zoom - 1.5).abs() < 1e-5);
    }

    #[test]
    fn topmost_layer_at_picks_frontmost_visible_layer() {
        let mut scene = sample_scene();
        assert_eq!(scene.topmost_layer_at(0.75, 0.75), Some(1));
        assert_eq!(scene.topmost_layer_at(0.10, 0.10), Some(0));

        // Locking top layer skips it for dragging while still keeping it visible
        scene.layers[1].locked = true;
        assert_eq!(scene.topmost_draggable_layer_at(0.75, 0.75), Some(0));

        // Hiding top overlay falls through to display layer underneath
        scene.layers[1].visible = false;
        assert_eq!(scene.topmost_layer_at(0.75, 0.75), Some(0));
    }

    #[test]
    fn layer_z_ordering_moves_up_and_down_safely() {
        let mut scene = sample_scene();
        assert_eq!(scene.move_layer_up(0), Some(1));
        assert_eq!(scene.layers[1].id, 10);
        assert_eq!(scene.move_layer_up(1), None);

        assert_eq!(scene.move_layer_down(1), Some(0));
        assert_eq!(scene.layers[0].id, 10);
        assert_eq!(scene.move_layer_down(0), None);
    }

    #[test]
    fn layer_front_back_and_drag_reorder_preserve_stack_order() {
        let mut scene = sample_scene();
        scene.layers.push(Layer {
            id: 12,
            name: "Rank".to_owned(),
            kind: LayerKind::SolidColor {
                rgba: [0.0, 0.0, 0.0, 1.0],
            },
            transform: LayerTransform::fullscreen(),
            vertical_transform: None,
            visible: true,
            visible_vertical: true,
            locked: false,
        });
        // Initial: [10, 11, 12]
        assert_eq!(scene.move_layer_to_front(0), Some(2));
        assert_eq!(
            scene.layers.iter().map(|l| l.id).collect::<Vec<_>>(),
            vec![11, 12, 10]
        );
        assert_eq!(scene.move_layer_to_back(2), Some(0));
        assert_eq!(
            scene.layers.iter().map(|l| l.id).collect::<Vec<_>>(),
            vec![10, 11, 12]
        );
        assert!(scene.reorder_layer(2, 0));
        assert_eq!(
            scene.layers.iter().map(|l| l.id).collect::<Vec<_>>(),
            vec![12, 10, 11]
        );
        assert!(scene.reorder_layer(0, 1));
        assert_eq!(
            scene.layers.iter().map(|l| l.id).collect::<Vec<_>>(),
            vec![10, 12, 11]
        );
        assert!(!scene.reorder_layer(1, 1));
    }

    #[test]
    fn transform_clamp_and_translate_preserve_valid_bounds() {
        let mut t = LayerTransform::from_box(0.5, 0.5, 0.01, -0.2, 1.8, 0.9);
        t.zoom = 9.0;
        t.crop_left = 0.8;
        t.clamp_valid();
        assert!(t.width >= 0.05 && t.height >= 0.05);
        assert!((t.opacity - 1.0).abs() < 1e-5);
        assert!(t.corner_radius <= 0.5);
        assert!((t.zoom - 3.0).abs() < 1e-5);
        assert!((t.crop_left - 0.45).abs() < 1e-5);

        t.translate(0.1, -0.2);
        assert!((t.x - 0.6).abs() < 1e-5);
        assert!((t.y - 0.3).abs() < 1e-5);
    }
}
