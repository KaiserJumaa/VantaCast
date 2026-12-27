//! Crisp 1.5px vector icons drawn directly via egui::Painter (zero emojis).

use eframe::egui::{self, Color32, Painter, Pos2, Rect, Stroke, StrokeKind, Vec2};

#[derive(Debug, Clone, Copy)]
pub enum IconKind {
    Bolt,
    Monitor,
    Camera,
    Image,
    Speaker,
    Mic,
    Gear,
    Plus,
    Minus,
    Eye,
    EyeOff,
    Lock,
    Unlock,
    Sidebar,
}

/// Allocates a square icon slot and paints the icon cleanly centered inside it.
pub fn draw(ui: &mut egui::Ui, kind: IconKind, size: f32, color: Color32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
    paint(ui.painter(), rect, kind, color);
    resp
}

/// Paints a crisp vector icon directly inside an arbitrary square `rect`.
pub fn paint(p: &Painter, rect: Rect, kind: IconKind, color: Color32) {
    let x = |t: f32| rect.left() + rect.width() * t;
    let y = |t: f32| rect.top() + rect.height() * t;
    let stroke = Stroke::new(1.45, color);

    match kind {
        IconKind::Bolt => {
            let pts = vec![
                Pos2::new(x(0.58), y(0.08)),
                Pos2::new(x(0.16), y(0.55)),
                Pos2::new(x(0.50), y(0.55)),
                Pos2::new(x(0.42), y(0.92)),
                Pos2::new(x(0.84), y(0.45)),
                Pos2::new(x(0.50), y(0.45)),
                Pos2::new(x(0.58), y(0.08)),
            ];
            p.line(pts, Stroke::new(1.6, color));
        }
        IconKind::Monitor => {
            let screen = Rect::from_min_max(
                Pos2::new(x(0.08), y(0.12)),
                Pos2::new(x(0.92), y(0.70)),
            );
            p.rect_stroke(screen, 2.0, stroke, StrokeKind::Inside);
            p.line_segment([Pos2::new(x(0.50), y(0.70)), Pos2::new(x(0.50), y(0.88))], stroke);
            p.line_segment([Pos2::new(x(0.28), y(0.88)), Pos2::new(x(0.72), y(0.88))], stroke);
        }
        IconKind::Camera => {
            let body = Rect::from_min_max(
                Pos2::new(x(0.08), y(0.22)),
                Pos2::new(x(0.66), y(0.78)),
            );
            p.rect_stroke(body, 2.0, stroke, StrokeKind::Inside);
            let lens = vec![
                Pos2::new(x(0.66), y(0.42)),
                Pos2::new(x(0.92), y(0.26)),
                Pos2::new(x(0.92), y(0.74)),
                Pos2::new(x(0.66), y(0.58)),
            ];
            p.line(lens, stroke);
        }
        IconKind::Image => {
            let frame = Rect::from_min_max(
                Pos2::new(x(0.10), y(0.14)),
                Pos2::new(x(0.90), y(0.86)),
            );
            p.rect_stroke(frame, 2.0, stroke, StrokeKind::Inside);
            p.circle_filled(Pos2::new(x(0.34), y(0.36)), rect.width() * 0.08, color);
            let mtns = vec![
                Pos2::new(x(0.16), y(0.80)),
                Pos2::new(x(0.44), y(0.52)),
                Pos2::new(x(0.62), y(0.68)),
                Pos2::new(x(0.76), y(0.56)),
                Pos2::new(x(0.86), y(0.76)),
            ];
            p.line(mtns, stroke);
        }
        IconKind::Speaker => {
            let cone = vec![
                Pos2::new(x(0.12), y(0.38)),
                Pos2::new(x(0.32), y(0.38)),
                Pos2::new(x(0.56), y(0.18)),
                Pos2::new(x(0.56), y(0.82)),
                Pos2::new(x(0.32), y(0.62)),
                Pos2::new(x(0.12), y(0.62)),
                Pos2::new(x(0.12), y(0.38)),
            ];
            p.line(cone, stroke);
            p.line_segment([Pos2::new(x(0.72), y(0.36)), Pos2::new(x(0.72), y(0.64))], stroke);
            p.line_segment([Pos2::new(x(0.86), y(0.24)), Pos2::new(x(0.86), y(0.76))], stroke);
        }
        IconKind::Mic => {
            let capsule = Rect::from_min_max(
                Pos2::new(x(0.34), y(0.10)),
                Pos2::new(x(0.66), y(0.58)),
            );
            p.rect_stroke(capsule, rect.width() * 0.16, stroke, StrokeKind::Inside);
            let arc = vec![
                Pos2::new(x(0.22), y(0.48)),
                Pos2::new(x(0.26), y(0.68)),
                Pos2::new(x(0.50), y(0.76)),
                Pos2::new(x(0.74), y(0.68)),
                Pos2::new(x(0.78), y(0.48)),
            ];
            p.line(arc, stroke);
            p.line_segment([Pos2::new(x(0.50), y(0.76)), Pos2::new(x(0.50), y(0.92))], stroke);
            p.line_segment([Pos2::new(x(0.34), y(0.92)), Pos2::new(x(0.66), y(0.92))], stroke);
        }
        IconKind::Gear => {
            let c = rect.center();
            p.circle_stroke(c, rect.width() * 0.22, stroke);
            for i in 0..6 {
                let ang = (i as f32) * std::f32::consts::TAU / 6.0;
                let r1 = rect.width() * 0.28;
                let r2 = rect.width() * 0.42;
                p.line_segment(
                    [
                        Pos2::new(c.x + ang.cos() * r1, c.y + ang.sin() * r1),
                        Pos2::new(c.x + ang.cos() * r2, c.y + ang.sin() * r2),
                    ],
                    stroke,
                );
            }
        }
        IconKind::Plus => {
            p.line_segment([Pos2::new(x(0.50), y(0.18)), Pos2::new(x(0.50), y(0.82))], stroke);
            p.line_segment([Pos2::new(x(0.18), y(0.50)), Pos2::new(x(0.82), y(0.50))], stroke);
        }
        IconKind::Minus => {
            p.line_segment([Pos2::new(x(0.18), y(0.50)), Pos2::new(x(0.82), y(0.50))], stroke);
        }
        IconKind::Eye | IconKind::EyeOff => {
            let top = vec![
                Pos2::new(x(0.08), y(0.50)),
                Pos2::new(x(0.30), y(0.24)),
                Pos2::new(x(0.70), y(0.24)),
                Pos2::new(x(0.92), y(0.50)),
            ];
            let bot = vec![
                Pos2::new(x(0.08), y(0.50)),
                Pos2::new(x(0.30), y(0.76)),
                Pos2::new(x(0.70), y(0.76)),
                Pos2::new(x(0.92), y(0.50)),
            ];
            p.line(top, stroke);
            p.line(bot, stroke);
            p.circle_filled(rect.center(), rect.width() * 0.12, color);
            if matches!(kind, IconKind::EyeOff) {
                p.line_segment([Pos2::new(x(0.14), y(0.14)), Pos2::new(x(0.86), y(0.86))], stroke);
            }
        }
        IconKind::Lock | IconKind::Unlock => {
            let body = Rect::from_min_max(
                Pos2::new(x(0.18), y(0.46)),
                Pos2::new(x(0.82), y(0.90)),
            );
            p.rect_stroke(body, 2.0, stroke, StrokeKind::Inside);
            if matches!(kind, IconKind::Lock) {
                let shackle = vec![
                    Pos2::new(x(0.32), y(0.46)),
                    Pos2::new(x(0.32), y(0.24)),
                    Pos2::new(x(0.50), y(0.14)),
                    Pos2::new(x(0.68), y(0.24)),
                    Pos2::new(x(0.68), y(0.46)),
                ];
                p.line(shackle, stroke);
            } else {
                let shackle = vec![
                    Pos2::new(x(0.32), y(0.46)),
                    Pos2::new(x(0.32), y(0.24)),
                    Pos2::new(x(0.50), y(0.14)),
                    Pos2::new(x(0.68), y(0.24)),
                ];
                p.line(shackle, stroke);
            }
        }
        IconKind::Sidebar => {
            let outer = Rect::from_min_max(
                Pos2::new(x(0.10), y(0.14)),
                Pos2::new(x(0.90), y(0.86)),
            );
            p.rect_stroke(outer, 2.0, stroke, StrokeKind::Inside);
            p.line_segment([Pos2::new(x(0.64), y(0.14)), Pos2::new(x(0.64), y(0.86))], stroke);
        }
    }
}

/// Draws a tiny solid status indicator dot.
pub fn status_dot(ui: &mut egui::Ui, radius: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(radius * 2.4), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), radius, color);
}
