//! Obsidian Monochrome studio theme and clean Windows typography for VantaCast.
//!
//! Styled from `21ar/open-ui` `guides/apps/apple-476432a3/DESIGN.md` and `1590755623`:
//! true OLED obsidian black wells, matte charcoal cards, crisp white active capsules,
//! razor-thin neutral hairlines, and restrained semantic indicators only where needed.

use eframe::egui::{self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, Stroke};
use std::path::Path;
use std::sync::Arc;

pub const BG_DEEP: Color32 = Color32::from_rgb(5, 5, 6);
pub const VIEWPORT_BG: Color32 = Color32::from_rgb(0, 0, 0);
pub const SURFACE: Color32 = Color32::from_rgb(11, 11, 13);
pub const ELEVATED: Color32 = Color32::from_rgb(20, 20, 23);
pub const HOVER: Color32 = Color32::from_rgb(30, 30, 34);
pub const LINE: Color32 = Color32::from_rgb(36, 36, 40);
pub const LINE_STRONG: Color32 = Color32::from_rgb(58, 58, 64);
pub const INK: Color32 = Color32::from_rgb(245, 245, 247);
pub const MUTED: Color32 = Color32::from_rgb(142, 142, 147);
pub const ACCENT: Color32 = Color32::from_rgb(255, 255, 255);
pub const ACCENT_SOFT: Color32 = Color32::from_rgb(28, 28, 32);
pub const CAPSULE_ACTIVE: Color32 = Color32::from_rgb(245, 245, 247);
pub const INK_ON_WHITE: Color32 = Color32::from_rgb(8, 8, 10);
pub const OK: Color32 = Color32::from_rgb(48, 209, 88);
pub const WARN: Color32 = Color32::from_rgb(255, 159, 10);
pub const LIVE: Color32 = Color32::from_rgb(255, 69, 58);
pub const TWITCH: Color32 = Color32::from_rgb(145, 70, 255);
pub const TIKTOK: Color32 = Color32::from_rgb(254, 44, 85);
pub const YOUTUBE: Color32 = Color32::from_rgb(239, 68, 68);
pub const KICK: Color32 = Color32::from_rgb(83, 252, 24);

pub fn apply_studio_theme(ctx: &egui::Context) {
    install_clean_fonts(ctx);

    let mut visuals = egui::Visuals::dark();
    visuals.dark_mode = true;
    visuals.panel_fill = SURFACE;
    visuals.window_fill = SURFACE;
    visuals.extreme_bg_color = BG_DEEP;
    visuals.faint_bg_color = ELEVATED;
    visuals.override_text_color = Some(INK);

    visuals.widgets.noninteractive.bg_fill = SURFACE;
    visuals.widgets.noninteractive.weak_bg_fill = ELEVATED;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, LINE);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, INK);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(8);

    visuals.widgets.inactive.bg_fill = ELEVATED;
    visuals.widgets.inactive.weak_bg_fill = ELEVATED;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, LINE);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, INK);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(7);

    visuals.widgets.hovered.bg_fill = HOVER;
    visuals.widgets.hovered.weak_bg_fill = HOVER;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, LINE_STRONG);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, ACCENT);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(7);

    visuals.widgets.active.bg_fill = CAPSULE_ACTIVE;
    visuals.widgets.active.weak_bg_fill = CAPSULE_ACTIVE;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, INK_ON_WHITE);
    visuals.widgets.active.corner_radius = CornerRadius::same(7);

    visuals.selection.bg_fill = ACCENT_SOFT;
    visuals.selection.stroke = Stroke::new(1.0, ACCENT);

    ctx.set_visuals_of(egui::Theme::Dark, visuals);

    ctx.style_mut_of(egui::Theme::Dark, |style| {
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
        style.spacing.window_margin = egui::Margin::same(8);
    });
}

fn install_clean_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    let sans_candidates = [
        r"C:\Windows\Fonts\SegUIVar.ttf",
        r"C:\Windows\Fonts\segoeui.ttf",
    ];
    for path in sans_candidates {
        if let Ok(bytes) = std::fs::read(Path::new(path)) {
            fonts
                .font_data
                .insert("studio_sans".to_owned(), Arc::new(FontData::from_owned(bytes)));
            if let Some(family) = fonts.families.get_mut(&FontFamily::Proportional) {
                family.insert(0, "studio_sans".to_owned());
            }
            break;
        }
    }

    let mono_candidates = [
        r"C:\Windows\Fonts\CascadiaMono.ttf",
        r"C:\Windows\Fonts\consola.ttf",
    ];
    for path in mono_candidates {
        if let Ok(bytes) = std::fs::read(Path::new(path)) {
            fonts
                .font_data
                .insert("studio_mono".to_owned(), Arc::new(FontData::from_owned(bytes)));
            if let Some(family) = fonts.families.get_mut(&FontFamily::Monospace) {
                family.insert(0, "studio_mono".to_owned());
            }
            break;
        }
    }

    ctx.set_fonts(fonts);
}

pub fn dock_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::same(10))
}
