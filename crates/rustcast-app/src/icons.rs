//! Crisp 1.5px vector icons drawn directly via egui::Painter (zero emojis).

use eframe::egui::{self, Color32, Pos2, Rect, Stroke, Vec2};

/// Draws a sharp lightning-bolt brand mark.
pub fn bolt(ui: &mut egui::Ui, size: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
    let p = ui.painter();
    let x = |t: f32| rect.left() + rect.width() * t;
    let y = |t: f32| rect.top() + rect.height() * t;
    let stroke = Stroke::new(1.6, color);

    let pts = [
        Pos2::new(x(0.58), y(0.10)),
        Pos2::new(x(0.18), y(0.56)),
        Pos2::new(x(0.52), y(0.56)),
        Pos2::new(x(0.42), y(0.92)),
        Pos2::new(x(0.84), y(0.44)),
        Pos2::new(x(0.50), y(0.44)),
        Pos2::new(x(0.58), y(0.10)),
    ];
    p.line(pts.to_vec(), stroke);
}

/// Draws a tiny solid status indicator dot.
pub fn status_dot(ui: &mut egui::Ui, radius: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(radius * 2.4), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), radius, color);
}

/// Draws a minimal monitor outline icon.
pub fn monitor(ui: &mut egui::Ui, size: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
    let p = ui.painter();
    let stroke = Stroke::new(1.4, color);
    let screen = Rect::from_min_max(
        Pos2::new(rect.left() + 1.0, rect.top() + 2.0),
        Pos2::new(rect.right() - 1.0, rect.bottom() - 4.0),
    );
    p.rect_stroke(screen, 2.0, stroke, egui::StrokeKind::Inside);
    let cx = rect.center().x;
    p.line_segment(
        [Pos2::new(cx, screen.bottom()), Pos2::new(cx, rect.bottom() - 1.0)],
        stroke,
    );
    p.line_segment(
        [
            Pos2::new(cx - size * 0.24, rect.bottom() - 1.0),
            Pos2::new(cx + size * 0.24, rect.bottom() - 1.0),
        ],
        stroke,
    );
}
