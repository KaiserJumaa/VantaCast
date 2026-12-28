//! Scene, layer, and normalized GPU transform models for RustCast.

use serde::{Deserialize, Serialize};

/// Output canvas aspect/resolution preset.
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

/// Normalized `[0.0..1.0]` rectangle & visual properties on the compositing canvas.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LayerTransform {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub opacity: f32,
    pub corner_radius: f32,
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
        }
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
    }
}

/// Source kind backing a composited layer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum LayerKind {
    DisplayCapture { monitor_index: usize },
    WindowCapture { hwnd: isize, title: String },
    ImageOverlay { path: String },
    SolidColor { rgba: [f32; 4] },
    WebOverlay { url: String, width: u32, height: u32, refresh_secs: u32 },
}

/// A single composited visual layer inside a [`Scene`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Layer {
    pub id: u64,
    pub name: String,
    pub kind: LayerKind,
    pub transform: LayerTransform,
    pub visible: bool,
    pub locked: bool,
}

/// An ordered stack of layers (index 0 = bottom/back, last index = top/front).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scene {
    pub id: u64,
    pub name: String,
    pub layers: Vec<Layer>,
}

impl Scene {
    /// Returns the index of the frontmost visible, unlocked layer containing normalized point `(nx, ny)`.
    pub fn topmost_draggable_layer_at(&self, nx: f32, ny: f32) -> Option<usize> {
        self.layers
            .iter()
            .enumerate()
            .rev()
            .find(|(_, layer)| {
                layer.visible && !layer.locked && layer.transform.contains_point(nx, ny)
            })
            .map(|(idx, _)| idx)
    }

    /// Returns the index of the frontmost visible layer containing normalized point `(nx, ny)`.
    pub fn topmost_layer_at(&self, nx: f32, ny: f32) -> Option<usize> {
        self.layers
            .iter()
            .enumerate()
            .rev()
            .find(|(_, layer)| layer.visible && layer.transform.contains_point(nx, ny))
            .map(|(idx, _)| idx)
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
                    visible: true,
                    locked: false,
                },
                Layer {
                    id: 11,
                    name: "Overlay".to_owned(),
                    kind: LayerKind::SolidColor {
                        rgba: [0.1, 0.2, 0.3, 1.0],
                    },
                    transform: LayerTransform {
                        x: 0.65,
                        y: 0.65,
                        width: 0.30,
                        height: 0.30,
                        opacity: 1.0,
                        corner_radius: 0.04,
                    },
                    visible: true,
                    locked: false,
                },
            ],
        }
    }

    #[test]
    fn canvas_presets_return_expected_dimensions() {
        assert_eq!(CanvasPreset::Landscape16x9.dimensions(), [1920, 1080]);
        assert_eq!(CanvasPreset::Vertical9x16.dimensions(), [1080, 1920]);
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
    fn transform_clamp_and_translate_preserve_valid_bounds() {
        let mut t = LayerTransform {
            x: 0.5,
            y: 0.5,
            width: 0.01,
            height: -0.2,
            opacity: 1.8,
            corner_radius: 0.9,
        };
        t.clamp_valid();
        assert!(t.width >= 0.05 && t.height >= 0.05);
        assert!((t.opacity - 1.0).abs() < 1e-5);
        assert!(t.corner_radius <= 0.5);

        t.translate(0.1, -0.2);
        assert!((t.x - 0.6).abs() < 1e-5);
        assert!((t.y - 0.3).abs() < 1e-5);
    }
}
