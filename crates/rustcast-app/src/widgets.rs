//! Custom-painted RustCast studio widgets matching the Obsidian Pro hybrid design.

use crate::icons::{self, IconKind};
use crate::theme;
use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Pos2, Rect, Response, Sense, Stroke, StrokeKind,
    Vec2,
};

/// Tiny clickable vector icon button used in dock headers (+, -, gear).
pub fn icon_button(ui: &mut egui::Ui, kind: IconKind, tooltip: &str) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(20.0), Sense::click());
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(4), theme::HOVER);
    }
    let icon_rect = rect.shrink(3.5);
    let color = if resp.hovered() {
        theme::INK
    } else {
        theme::MUTED
    };
    icons::paint(ui.painter(), icon_rect, kind, color);
    resp.on_hover_text(tooltip)
}

/// OBS-style scene row with Apple `1590755623` high-contrast monochrome active capsule
/// (solid crisp white pill with dark ink when active, matte obsidian when inactive).
pub fn scene_row(ui: &mut egui::Ui, name: &str, hotkey: &str, selected: bool) -> Response {
    let width = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 29.0), Sense::click());

    let (fill, stroke, text_col, key_col) = if selected {
        (
            theme::CAPSULE_ACTIVE,
            Stroke::NONE,
            theme::INK_ON_WHITE,
            Color32::from_rgb(72, 72, 78),
        )
    } else if resp.is_pointer_button_down_on() {
        (theme::ACCENT_SOFT, Stroke::new(1.0, theme::LINE_STRONG), theme::INK, theme::MUTED)
    } else if resp.hovered() {
        (theme::HOVER, Stroke::new(1.0, theme::LINE), theme::INK, theme::MUTED)
    } else {
        (theme::ELEVATED, Stroke::NONE, theme::INK, theme::MUTED)
    };

    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(8), fill);
    if stroke != Stroke::NONE {
        p.rect_stroke(rect, CornerRadius::same(8), stroke, StrokeKind::Inside);
    }

    let label_clip = Rect::from_min_max(
        Pos2::new(rect.left() + 8.0, rect.top()),
        Pos2::new((rect.right() - 32.0).max(rect.left() + 12.0), rect.bottom()),
    );
    p.with_clip_rect(label_clip).text(
        Pos2::new(rect.left() + 10.0, rect.center().y),
        Align2::LEFT_CENTER,
        name,
        FontId::proportional(12.5),
        text_col,
    );
    p.text(
        Pos2::new(rect.right() - 10.0, rect.center().y),
        Align2::RIGHT_CENTER,
        hotkey,
        FontId::monospace(10.5),
        key_col,
    );
    resp
}

/// OBS-style source card row with Apple `1590755623` monochrome active capsule, left vector icon,
/// drag-to-reorder + right-click context support, and independent Lock + Visibility Eye toggles.
pub fn source_row(
    ui: &mut egui::Ui,
    icon: IconKind,
    name: &str,
    selected: bool,
    enabled: &mut bool,
    locked: &mut bool,
) -> Response {
    let width = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 29.0), Sense::click_and_drag());

    let eye_hit = Rect::from_min_max(Pos2::new(rect.right() - 26.0, rect.top()), rect.max);
    let lock_hit = Rect::from_min_max(
        Pos2::new(rect.right() - 50.0, rect.top()),
        Pos2::new(rect.right() - 26.0, rect.bottom()),
    );

    if resp.clicked()
        && let Some(pos) = resp.interact_pointer_pos()
    {
        if eye_hit.contains(pos) {
            *enabled = !*enabled;
        } else if lock_hit.contains(pos) {
            *locked = !*locked;
        }
    }

    let (fill, stroke) = if selected {
        (
            theme::CAPSULE_ACTIVE,
            if *locked {
                Stroke::new(1.2, theme::WARN)
            } else {
                Stroke::NONE
            },
        )
    } else if resp.is_pointer_button_down_on() {
        (theme::ACCENT_SOFT, Stroke::new(1.0, theme::LINE_STRONG))
    } else if resp.hovered() {
        (theme::HOVER, Stroke::new(1.0, theme::LINE))
    } else {
        (theme::ELEVATED, Stroke::NONE)
    };

    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(8), fill);
    if stroke != Stroke::NONE {
        p.rect_stroke(rect, CornerRadius::same(8), stroke, StrokeKind::Inside);
    }

    let icon_rect = Rect::from_center_size(
        Pos2::new(rect.left() + 16.0, rect.center().y),
        Vec2::splat(13.0),
    );
    icons::paint(
        p,
        icon_rect,
        icon,
        if selected {
            theme::INK_ON_WHITE
        } else if *enabled {
            theme::MUTED
        } else {
            Color32::from_rgb(76, 76, 82)
        },
    );

    // Clip label safely before the Lock + Eye icons
    let label_clip = Rect::from_min_max(
        Pos2::new(rect.left() + 28.0, rect.top()),
        Pos2::new(rect.right() - 52.0, rect.bottom()),
    );
    p.with_clip_rect(label_clip).text(
        Pos2::new(rect.left() + 30.0, rect.center().y),
        Align2::LEFT_CENTER,
        name,
        FontId::proportional(12.5),
        if selected {
            theme::INK_ON_WHITE
        } else if *enabled {
            theme::INK
        } else {
            theme::MUTED
        },
    );

    // Lock toggle icon
    let lock_rect = Rect::from_center_size(
        Pos2::new(rect.right() - 38.0, rect.center().y),
        Vec2::splat(13.0),
    );
    icons::paint(
        p,
        lock_rect,
        if *locked {
            IconKind::Lock
        } else {
            IconKind::Unlock
        },
        if *locked {
            if selected {
                Color32::from_rgb(180, 96, 0)
            } else {
                theme::WARN
            }
        } else if selected {
            Color32::from_rgb(100, 100, 108)
        } else {
            Color32::from_rgb(82, 82, 88)
        },
    );

    // Eye visibility toggle icon
    let eye_rect = Rect::from_center_size(
        Pos2::new(rect.right() - 14.0, rect.center().y),
        Vec2::splat(14.0),
    );
    icons::paint(
        p,
        eye_rect,
        if *enabled {
            IconKind::Eye
        } else {
            IconKind::EyeOff
        },
        if *enabled {
            if selected {
                theme::INK_ON_WHITE
            } else {
                theme::INK
            }
        } else if selected {
            Color32::from_rgb(120, 120, 128)
        } else {
            Color32::from_rgb(82, 82, 88)
        },
    );

    resp
}

/// Visual thumbnail preview card for the Add Source picker with pointer, touch, and keyboard focus states.
pub fn source_preview_card(
    ui: &mut egui::Ui,
    tex_id: Option<egui::TextureId>,
    title: &str,
    subtitle: &str,
    card_width: f32,
    focused: bool,
    loading: bool,
) -> Response {
    let thumb_h = (card_width * 9.0 / 16.0).round();
    let card_h = thumb_h + 44.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(card_width, card_h), Sense::click());

    let pressed = resp.is_pointer_button_down_on();
    let p = ui.painter();
    let fill = if pressed {
        theme::ACCENT_SOFT
    } else if resp.hovered() || focused {
        theme::HOVER
    } else {
        theme::ELEVATED
    };
    let (border_w, border) = if focused || pressed {
        (1.6, theme::ACCENT)
    } else if resp.hovered() {
        (1.2, Color32::from_rgba_unmultiplied(245, 245, 247, 175))
    } else {
        (1.0, theme::LINE)
    };

    p.rect_filled(rect, CornerRadius::same(9), fill);
    p.rect_stroke(
        rect,
        CornerRadius::same(9),
        Stroke::new(border_w, border),
        StrokeKind::Inside,
    );

    let thumb_rect = Rect::from_min_size(
        Pos2::new(rect.left() + 4.0, rect.top() + 4.0),
        Vec2::new(card_width - 8.0, thumb_h - 4.0),
    );
    p.rect_filled(thumb_rect, CornerRadius::same(6), theme::VIEWPORT_BG);

    if let Some(id) = tex_id {
        p.image(
            id,
            thumb_rect,
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
    } else {
        p.text(
            thumb_rect.center(),
            Align2::CENTER_CENTER,
            if loading {
                "Loading preview..."
            } else {
                "Preview unavailable"
            },
            FontId::proportional(11.0),
            theme::MUTED,
        );
    }

    let text_clip = Rect::from_min_max(
        Pos2::new(rect.left() + 8.0, thumb_rect.bottom() + 4.0),
        Pos2::new(rect.right() - 8.0, rect.bottom() - 4.0),
    );
    let cp = p.with_clip_rect(text_clip);
    cp.text(
        Pos2::new(rect.left() + 8.0, thumb_rect.bottom() + 13.0),
        Align2::LEFT_CENTER,
        title,
        FontId::proportional(12.0),
        if focused { theme::ACCENT } else { theme::INK },
    );
    cp.text(
        Pos2::new(rect.left() + 8.0, thumb_rect.bottom() + 29.0),
        Align2::LEFT_CENTER,
        subtitle,
        FontId::monospace(10.5),
        theme::MUTED,
    );

    resp
}

/// Sleek studio audio channel: clickable mute icon, label, dB readout, optional remove,
/// device picker slot, live segmented VU meter bar, and slim solid-cyan slider.
#[allow(clippy::too_many_arguments)]
pub fn audio_channel_controls(
    ui: &mut egui::Ui,
    icon: IconKind,
    label: &str,
    volume: &mut f32,
    muted: &mut bool,
    meter_level: f32,
    can_remove: bool,
) -> bool {
    let width = ui.available_width();
    let mut remove_clicked = false;

    // Header row: clickable mute icon + label on left, dB + optional remove on right
    let (hdr_rect, _) = ui.allocate_exact_size(Vec2::new(width, 16.0), Sense::hover());

    let mute_hit = Rect::from_min_size(hdr_rect.min, Vec2::new(18.0, 18.0));
    let mute_resp = ui.interact(
        mute_hit,
        ui.scope_id().with(label).with("mute"),
        Sense::click(),
    );
    if mute_resp.clicked() {
        *muted = !*muted;
    }

    let right_margin = if can_remove { 20.0 } else { 0.0 };
    if can_remove {
        let rm_hit = Rect::from_min_size(
            Pos2::new(hdr_rect.right() - 16.0, hdr_rect.top() + 1.0),
            Vec2::splat(16.0),
        );
        let rm_resp = ui.interact(
            rm_hit,
            ui.scope_id().with(label).with("rm"),
            Sense::click(),
        );
        if rm_resp.clicked() {
            remove_clicked = true;
        }
        let rm_col = if rm_resp.hovered() {
            theme::LIVE
        } else {
            theme::MUTED
        };
        let p = ui.painter();
        p.line_segment(
            [
                Pos2::new(rm_hit.left() + 4.0, rm_hit.top() + 4.0),
                Pos2::new(rm_hit.right() - 4.0, rm_hit.bottom() - 4.0),
            ],
            Stroke::new(1.3, rm_col),
        );
        p.line_segment(
            [
                Pos2::new(rm_hit.right() - 4.0, rm_hit.top() + 4.0),
                Pos2::new(rm_hit.left() + 4.0, rm_hit.bottom() - 4.0),
            ],
            Stroke::new(1.3, rm_col),
        );
    }

    let p = ui.painter();
    let ic_rect = Rect::from_center_size(
        Pos2::new(hdr_rect.left() + 7.0, hdr_rect.center().y),
        Vec2::splat(13.0),
    );
    let ic_color = if *muted {
        theme::LIVE
    } else if mute_resp.hovered() {
        theme::ACCENT
    } else {
        theme::MUTED
    };
    icons::paint(p, ic_rect, icon, ic_color);
    if *muted {
        p.line_segment(
            [
                Pos2::new(ic_rect.left(), ic_rect.top()),
                Pos2::new(ic_rect.right(), ic_rect.bottom()),
            ],
            Stroke::new(1.5, theme::LIVE),
        );
    }

    let label_clip = Rect::from_min_max(
        Pos2::new(hdr_rect.left() + 18.0, hdr_rect.top()),
        Pos2::new(
            (hdr_rect.right() - right_margin - 52.0).max(hdr_rect.left() + 24.0),
            hdr_rect.bottom(),
        ),
    );
    p.with_clip_rect(label_clip).text(
        Pos2::new(hdr_rect.left() + 20.0, hdr_rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(12.0),
        if *muted { theme::MUTED } else { theme::INK },
    );

    let db_text = if *muted {
        "MUTED".to_owned()
    } else if *volume <= 0.005 {
        "-inf dB".to_owned()
    } else {
        let db = 20.0 * volume.log10();
        format!("{:+.1} dB", db)
    };
    p.text(
        Pos2::new(hdr_rect.right() - right_margin, hdr_rect.center().y),
        Align2::RIGHT_CENTER,
        db_text,
        FontId::monospace(11.0),
        if *muted { theme::LIVE } else { theme::MUTED },
    );

    // VU meter bar (sleek 5px pill with emerald -> cyan -> amber zones)
    let (meter_rect, _) = ui.allocate_exact_size(Vec2::new(width, 6.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(meter_rect, CornerRadius::same(3), theme::BG_DEEP);

    let clamped = if *muted {
        0.0
    } else {
        meter_level.clamp(0.0, 1.0)
    };
    if clamped > 0.01 {
        let fill_w = meter_rect.width() * clamped;
        let g_end = (meter_rect.width() * 0.62).min(fill_w);
        if g_end > 0.0 {
            let r = Rect::from_min_size(meter_rect.min, Vec2::new(g_end, meter_rect.height()));
            p.rect_filled(r, CornerRadius::same(3), theme::OK);
        }
        if fill_w > meter_rect.width() * 0.58 {
            let c_start = meter_rect.left() + meter_rect.width() * 0.58;
            let c_end = (meter_rect.left() + meter_rect.width() * 0.86)
                .min(meter_rect.left() + fill_w);
            if c_end > c_start {
                let r = Rect::from_min_max(
                    Pos2::new(c_start, meter_rect.top()),
                    Pos2::new(c_end, meter_rect.bottom()),
                );
                p.rect_filled(r, CornerRadius::same(2), theme::ACCENT);
            }
        }
        if fill_w > meter_rect.width() * 0.84 {
            let w_start = meter_rect.left() + meter_rect.width() * 0.84;
            let w_end = meter_rect.left() + fill_w;
            let r = Rect::from_min_max(
                Pos2::new(w_start, meter_rect.top()),
                Pos2::new(w_end, meter_rect.bottom()),
            );
            p.rect_filled(r, CornerRadius::same(2), theme::WARN);
        }
    }

    // Custom slim slider (4px track + solid crisp white thumb)
    let (sl_rect, sl_resp) = ui.allocate_exact_size(Vec2::new(width, 13.0), Sense::click_and_drag());
    if (sl_resp.clicked() || sl_resp.dragged())
        && let Some(pos) = sl_resp.interact_pointer_pos()
    {
        let pad = 6.0;
        let t = ((pos.x - (sl_rect.left() + pad)) / (sl_rect.width() - pad * 2.0)).clamp(0.0, 1.0);
        *volume = t;
        if t > 0.0 && *muted {
            *muted = false;
        }
    }

    let p = ui.painter();
    let pad = 6.0;
    let track_y = sl_rect.center().y;
    let track_left = sl_rect.left() + pad;
    let track_right = sl_rect.right() - pad;
    let track_rect = Rect::from_min_max(
        Pos2::new(track_left, track_y - 2.0),
        Pos2::new(track_right, track_y + 2.0),
    );
    p.rect_filled(track_rect, CornerRadius::same(2), theme::ELEVATED);

    let active_col = if *muted { theme::MUTED } else { theme::ACCENT };
    let thumb_x = track_left + (track_right - track_left) * volume.clamp(0.0, 1.0);
    let active_track = Rect::from_min_max(
        Pos2::new(track_left, track_y - 2.0),
        Pos2::new(thumb_x, track_y + 2.0),
    );
    p.rect_filled(active_track, CornerRadius::same(2), active_col);

    let thumb_r = if sl_resp.hovered() || sl_resp.dragged() {
        6.0
    } else {
        5.0
    };
    p.circle_filled(Pos2::new(thumb_x, track_y), thumb_r, active_col);
    p.circle_stroke(
        Pos2::new(thumb_x, track_y),
        thumb_r,
        Stroke::new(1.5, theme::BG_DEEP),
    );

    remove_clicked
}

/// Compact Master Bus output VU meter shown at the top of the Audio Mixer dock.
pub fn master_meter_bar(ui: &mut egui::Ui, meter_level: f32) {
    let width = ui.available_width();
    let (row_rect, _) = ui.allocate_exact_size(Vec2::new(width, 14.0), Sense::hover());
    let p = ui.painter();

    p.text(
        Pos2::new(row_rect.left(), row_rect.center().y),
        Align2::LEFT_CENTER,
        "MASTER",
        FontId::monospace(10.0),
        theme::MUTED,
    );

    let bar_left = row_rect.left() + 50.0;
    let bar_rect = Rect::from_min_max(
        Pos2::new(bar_left, row_rect.center().y - 3.0),
        Pos2::new(row_rect.right(), row_rect.center().y + 3.0),
    );
    p.rect_filled(bar_rect, CornerRadius::same(3), theme::BG_DEEP);

    let clamped = meter_level.clamp(0.0, 1.0);
    if clamped > 0.01 {
        let fill_w = bar_rect.width() * clamped;
        let g_end = (bar_rect.width() * 0.62).min(fill_w);
        if g_end > 0.0 {
            let r = Rect::from_min_size(bar_rect.min, Vec2::new(g_end, bar_rect.height()));
            p.rect_filled(r, CornerRadius::same(3), theme::OK);
        }
        if fill_w > bar_rect.width() * 0.58 {
            let c_start = bar_rect.left() + bar_rect.width() * 0.58;
            let c_end = (bar_rect.left() + bar_rect.width() * 0.86)
                .min(bar_rect.left() + fill_w);
            if c_end > c_start {
                let r = Rect::from_min_max(
                    Pos2::new(c_start, bar_rect.top()),
                    Pos2::new(c_end, bar_rect.bottom()),
                );
                p.rect_filled(r, CornerRadius::same(2), theme::ACCENT);
            }
        }
        if fill_w > bar_rect.width() * 0.84 {
            let w_start = bar_rect.left() + bar_rect.width() * 0.84;
            let w_end = bar_rect.left() + fill_w;
            let r = Rect::from_min_max(
                Pos2::new(w_start, bar_rect.top()),
                Pos2::new(w_end, bar_rect.bottom()),
            );
            p.rect_filled(r, CornerRadius::same(2), theme::WARN);
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum StudioButtonStyle {
    Primary,
    Danger,
    ActiveWarn,
    Subtle,
}

/// Compact pill button for the top bar with a leading 1.5px vector icon.
/// Uses Apple monochrome styling: solid white active capsule when `accent_color == Some(theme::ACCENT)`,
/// or crisp matte obsidian pill with subtle semantic border when status-tinted.
pub fn top_pill_button(
    ui: &mut egui::Ui,
    icon: IconKind,
    label: &str,
    accent_color: Option<Color32>,
) -> Response {
    let is_white_capsule = accent_color == Some(theme::ACCENT);
    let fg = if is_white_capsule {
        theme::INK_ON_WHITE
    } else {
        accent_color.unwrap_or(theme::INK)
    };
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        FontId::proportional(12.0),
        fg,
    );
    let width = 10.0 + 13.0 + 6.0 + galley.size().x + 10.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 26.0), Sense::click());

    let fill = if is_white_capsule {
        if resp.is_pointer_button_down_on() {
            Color32::from_rgb(212, 212, 218)
        } else if resp.hovered() {
            Color32::WHITE
        } else {
            theme::CAPSULE_ACTIVE
        }
    } else if resp.is_pointer_button_down_on() {
        theme::ACCENT_SOFT
    } else if resp.hovered() {
        theme::HOVER
    } else {
        theme::ELEVATED
    };
    let stroke = if is_white_capsule {
        Stroke::NONE
    } else if resp.hovered() {
        Stroke::new(1.0, accent_color.unwrap_or(theme::LINE_STRONG))
    } else {
        Stroke::new(1.0, accent_color.unwrap_or(theme::LINE))
    };

    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(8), fill);
    if stroke != Stroke::NONE {
        p.rect_stroke(rect, CornerRadius::same(8), stroke, StrokeKind::Inside);
    }

    let ic_rect = Rect::from_center_size(Pos2::new(rect.left() + 16.5, rect.center().y), Vec2::splat(13.0));
    icons::paint(p, ic_rect, icon, fg);
    p.galley(
        Pos2::new(rect.left() + 29.0, rect.center().y - galley.size().y * 0.5),
        galley,
        fg,
    );
    resp
}

/// Centered, crisp Apple monochrome studio control button with optional leading vector icon.
pub fn studio_button(
    ui: &mut egui::Ui,
    label: &str,
    icon: Option<IconKind>,
    style: StudioButtonStyle,
    height: f32,
) -> Response {
    let width = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click());
    let pressed = resp.is_pointer_button_down_on();

    let (fill, stroke, fg) = match style {
        StudioButtonStyle::Primary => (
            if pressed {
                Color32::from_rgb(208, 208, 214)
            } else if resp.hovered() {
                Color32::WHITE
            } else {
                theme::CAPSULE_ACTIVE
            },
            Stroke::NONE,
            theme::INK_ON_WHITE,
        ),
        StudioButtonStyle::Danger => (
            if pressed {
                Color32::from_rgb(220, 48, 40)
            } else if resp.hovered() {
                Color32::from_rgb(255, 92, 82)
            } else {
                theme::LIVE
            },
            Stroke::NONE,
            Color32::WHITE,
        ),
        StudioButtonStyle::ActiveWarn => (
            theme::ELEVATED,
            Stroke::new(1.0, theme::WARN),
            theme::WARN,
        ),
        StudioButtonStyle::Subtle => (
            if pressed {
                theme::ACCENT_SOFT
            } else if resp.hovered() {
                theme::HOVER
            } else {
                theme::ELEVATED
            },
            Stroke::new(
                1.0,
                if resp.hovered() {
                    theme::LINE_STRONG
                } else {
                    theme::LINE
                },
            ),
            theme::INK,
        ),
    };

    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(8), fill);
    if stroke != Stroke::NONE {
        p.rect_stroke(rect, CornerRadius::same(8), stroke, StrokeKind::Inside);
    }

    let cp = p.with_clip_rect(rect.shrink2(Vec2::new(5.0, 0.0)));
    let font_size = if rect.width() < 126.0 { 11.5 } else { 12.5 };
    if let Some(ic) = icon {
        let galley = cp.layout_no_wrap(label.to_owned(), FontId::proportional(font_size), fg);
        let total_w = 13.0 + 6.0 + galley.size().x;
        let start_x = (rect.center().x - total_w * 0.5).max(rect.left() + 6.0);
        let ic_rect =
            Rect::from_center_size(Pos2::new(start_x + 6.5, rect.center().y), Vec2::splat(13.0));
        icons::paint(&cp, ic_rect, ic, fg);
        cp.galley(
            Pos2::new(start_x + 19.0, rect.center().y - galley.size().y * 0.5),
            galley,
            fg,
        );
    } else {
        cp.text(
            rect.center(),
            Align2::CENTER_CENTER,
            label,
            FontId::proportional(font_size),
            fg,
        );
    }

    resp
}

/// Compact filter pill button (`All`, `TW`, `TT`, `YT`, `Kick`) for unified chat filtering.
pub fn filter_pill(ui: &mut egui::Ui, label: &str, active: bool, active_color: Color32) -> Response {
    let w = (label.len() as f32 * 6.8 + 14.0).max(30.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 20.0), Sense::click());
    let is_white = active_color == theme::ACCENT;
    let (fill, stroke, fg) = if active && is_white {
        (theme::CAPSULE_ACTIVE, Stroke::NONE, theme::INK_ON_WHITE)
    } else if active {
        (
            Color32::from_rgba_unmultiplied(
                active_color.r(),
                active_color.g(),
                active_color.b(),
                34,
            ),
            Stroke::new(1.0, active_color),
            theme::INK,
        )
    } else if resp.hovered() {
        (theme::HOVER, Stroke::new(1.0, theme::LINE_STRONG), theme::INK)
    } else {
        (theme::ELEVATED, Stroke::new(1.0, theme::LINE), theme::MUTED)
    };
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(6), fill);
    if stroke != Stroke::NONE {
        p.rect_stroke(rect, CornerRadius::same(6), stroke, StrokeKind::Inside);
    }
    p.text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        FontId::monospace(10.0),
        fg,
    );
    resp
}

/// Anchored segmented control with Apple `1590755623` / `1304148941` spring-animated solid white
/// sliding selection capsule inside a true-black obsidian pill well. Supports pointer/touch click
/// and keyboard navigation (Tab focus + Left/Right arrows + Enter/Space).
#[allow(clippy::too_many_arguments)]
pub fn segmented_control(
    ui: &mut egui::Ui,
    id_salt: &str,
    leading_icon: Option<IconKind>,
    options: &[&str],
    selected: usize,
    animated_pos: f32,
    height: f32,
    min_seg_width: f32,
) -> Option<usize> {
    if options.is_empty() {
        return None;
    }
    let count = options.len();
    let pad = 3.0;
    let icon_gutter = if leading_icon.is_some() { 24.0 } else { 0.0 };

    let mut seg_w = min_seg_width;
    for &opt in options {
        let g = ui.painter().layout_no_wrap(
            opt.to_owned(),
            FontId::proportional(11.5),
            theme::INK,
        );
        seg_w = seg_w.max(g.size().x + 18.0);
    }

    let total_w = icon_gutter + seg_w * count as f32 + pad * 2.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(total_w, height), Sense::click());

    let mut chosen: Option<usize> = None;

    // Pointer / touch activation: map release point inside the anchored track to segment index.
    let seg_origin_x = rect.left() + pad + icon_gutter;
    let seg_area_w = seg_w * count as f32;
    if resp.clicked()
        && let Some(pos) = resp.interact_pointer_pos()
    {
        if pos.x < seg_origin_x && count == 2 {
            chosen = Some(1 - selected.min(1));
        } else {
            let rel = ((pos.x - seg_origin_x) / seg_w).floor() as isize;
            let idx = rel.clamp(0, (count - 1) as isize) as usize;
            chosen = Some(idx);
        }
    }

    // Keyboard activation when focused via Tab
    let focused = resp.has_focus();
    if focused {
        let mut next_idx: Option<usize> = None;
        ui.input(|i| {
            if i.key_pressed(egui::Key::ArrowRight) {
                next_idx = Some((selected + 1) % count);
            } else if i.key_pressed(egui::Key::ArrowLeft) {
                next_idx = Some((selected + count - 1) % count);
            } else if i.key_pressed(egui::Key::Enter) || i.key_pressed(egui::Key::Space) {
                next_idx = Some((selected + 1) % count);
            }
        });
        if let Some(idx) = next_idx {
            chosen = Some(idx);
        }
    }

    let p = ui.painter();
    let track_border = if focused {
        Stroke::new(1.5, theme::ACCENT)
    } else if resp.hovered() {
        Stroke::new(1.0, theme::LINE_STRONG)
    } else {
        Stroke::new(1.0, theme::LINE)
    };
    p.rect_filled(rect, CornerRadius::same(9), theme::BG_DEEP);
    p.rect_stroke(rect, CornerRadius::same(9), track_border, StrokeKind::Inside);

    if let Some(icon) = leading_icon {
        let ic_rect = Rect::from_center_size(
            Pos2::new(rect.left() + 14.0, rect.center().y),
            Vec2::splat(13.0),
        );
        icons::paint(
            p,
            ic_rect,
            icon,
            if selected > 0 { theme::INK } else { theme::MUTED },
        );
    }

    // Spring-animated solid crisp white sliding active capsule (Apple 1590755623)
    let clamped_pos = animated_pos.clamp(0.0, (count - 1) as f32);
    let pill_x = seg_origin_x + clamped_pos * seg_w;
    let pill_rect = Rect::from_min_size(
        Pos2::new(pill_x, rect.top() + pad),
        Vec2::new(seg_w.min(seg_area_w), height - pad * 2.0),
    );
    let pill_fill = if resp.is_pointer_button_down_on() {
        Color32::from_rgb(214, 214, 220)
    } else {
        theme::CAPSULE_ACTIVE
    };
    p.rect_filled(pill_rect, CornerRadius::same(7), pill_fill);

    // Subtle hover highlight on hovered inactive segment
    let hover_seg = if resp.hovered() {
        resp.hover_pos().and_then(|pos| {
            if pos.x >= seg_origin_x {
                let idx = ((pos.x - seg_origin_x) / seg_w).floor() as isize;
                if idx >= 0 && (idx as usize) < count {
                    Some(idx as usize)
                } else {
                    None
                }
            } else {
                None
            }
        })
    } else {
        None
    };

    for (idx, &opt) in options.iter().enumerate() {
        let seg_rect = Rect::from_min_size(
            Pos2::new(seg_origin_x + idx as f32 * seg_w, rect.top() + pad),
            Vec2::new(seg_w, height - pad * 2.0),
        );
        if hover_seg == Some(idx) && idx != selected {
            p.rect_filled(
                seg_rect,
                CornerRadius::same(7),
                Color32::from_rgba_unmultiplied(245, 245, 247, 16),
            );
        }
        let dist = (clamped_pos - idx as f32).abs().clamp(0.0, 1.0);
        let text_col = if dist < 0.45 {
            theme::INK_ON_WHITE
        } else if hover_seg == Some(idx) {
            theme::INK
        } else {
            theme::MUTED
        };
        p.text(
            seg_rect.center(),
            Align2::CENTER_CENTER,
            opt,
            FontId::proportional(11.5),
            text_col,
        );
    }

    let _ = id_salt;
    chosen
}

/// Custom notched ruler scrub slider adapted from 21ar/open-ui Edits `1902100962`:
/// - Direct pointer scrub with crisp vertical tick ruler marks and live numeric readout
/// - Double-click resets to `default_value`
/// - Keyboard `ArrowLeft`/`ArrowRight` stepping when focused via `Tab`
///
/// Returns `true` when `*value` changed.
#[allow(clippy::too_many_arguments)]
pub fn ruler_slider(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    default_value: f32,
    readout: &str,
    accent: Color32,
) -> bool {
    let min_v = *range.start();
    let max_v = *range.end();
    let span = (max_v - min_v).max(1e-5);
    let width = ui.available_width();
    let mut changed = false;

    // Header row: label left, live monospace numeric readout right
    let (hdr_rect, _) = ui.allocate_exact_size(Vec2::new(width, 16.0), Sense::hover());
    let hp = ui.painter();
    hp.text(
        Pos2::new(hdr_rect.left(), hdr_rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(11.5),
        theme::MUTED,
    );
    hp.text(
        Pos2::new(hdr_rect.right(), hdr_rect.center().y),
        Align2::RIGHT_CENTER,
        readout,
        FontId::monospace(11.5),
        theme::INK,
    );

    // Ruler track (28px height for comfortable mouse & touch scrubbing)
    let (track_rect, resp) =
        ui.allocate_exact_size(Vec2::new(width, 28.0), Sense::click_and_drag());

    let pad_x = 10.0;
    let inner_l = track_rect.left() + pad_x;
    let inner_r = (track_rect.right() - pad_x).max(inner_l + 1.0);
    let inner_w = inner_r - inner_l;

    if resp.double_clicked() {
        *value = default_value.clamp(min_v, max_v);
        changed = true;
    } else if (resp.clicked() || resp.dragged())
        && let Some(pos) = resp.interact_pointer_pos()
    {
        let t = ((pos.x - inner_l) / inner_w).clamp(0.0, 1.0);
        let next = min_v + t * span;
        if (next - *value).abs() > 1e-4 {
            *value = next;
            changed = true;
        }
    }

    // Keyboard stepping when focused via Tab
    if resp.has_focus() {
        let step = span * 0.02;
        ui.input(|i| {
            if i.key_pressed(egui::Key::ArrowRight) {
                *value = (*value + step).clamp(min_v, max_v);
                changed = true;
            } else if i.key_pressed(egui::Key::ArrowLeft) {
                *value = (*value - step).clamp(min_v, max_v);
                changed = true;
            } else if i.key_pressed(egui::Key::Backspace) || i.key_pressed(egui::Key::Delete) {
                *value = default_value.clamp(min_v, max_v);
                changed = true;
            }
        });
    }

    let t = ((*value - min_v) / span).clamp(0.0, 1.0);
    let thumb_x = inner_l + t * inner_w;

    let p = ui.painter();
    let border = if resp.has_focus() || resp.dragged() {
        Stroke::new(1.4, accent)
    } else if resp.hovered() {
        Stroke::new(1.0, theme::LINE_STRONG)
    } else {
        Stroke::new(1.0, theme::LINE)
    };
    p.rect_filled(track_rect, CornerRadius::same(8), theme::BG_DEEP);

    // Subtle filled scrub bar behind the ticks up to the thumb
    let fill_rect = Rect::from_min_max(
        Pos2::new(track_rect.left() + 2.0, track_rect.top() + 2.0),
        Pos2::new(thumb_x.max(track_rect.left() + 4.0), track_rect.bottom() - 2.0),
    );
    p.rect_filled(
        fill_rect,
        CornerRadius::same(6),
        Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 28),
    );

    // Vertical ruler tick marks (monochrome Apple precision ticks)
    let ticks = 21;
    for i in 0..ticks {
        let frac = i as f32 / (ticks - 1) as f32;
        let tx = inner_l + frac * inner_w;
        let is_major = i % 5 == 0;
        let half_h = if is_major { 6.5 } else { 3.5 };
        let tick_col = if tx <= thumb_x {
            Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 175)
        } else {
            Color32::from_rgb(56, 56, 62)
        };
        p.line_segment(
            [
                Pos2::new(tx, track_rect.center().y - half_h),
                Pos2::new(tx, track_rect.center().y + half_h),
            ],
            Stroke::new(if is_major { 1.4 } else { 1.0 }, tick_col),
        );
    }

    // Crisp vertical capsule thumb
    let thumb_w = if resp.dragged() || resp.hovered() { 6.0 } else { 4.5 };
    let thumb_rect = Rect::from_center_size(
        Pos2::new(thumb_x, track_rect.center().y),
        Vec2::new(thumb_w, 20.0),
    );
    p.rect_filled(thumb_rect, CornerRadius::same(3), Color32::WHITE);
    p.rect_stroke(
        thumb_rect,
        CornerRadius::same(3),
        Stroke::new(1.0, theme::BG_DEEP),
        StrokeKind::Outside,
    );

    p.rect_stroke(track_rect, CornerRadius::same(8), border, StrokeKind::Inside);
    changed
}
