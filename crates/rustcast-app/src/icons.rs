//! Crisp 1.5px vector icons drawn directly via egui::Painter (zero emojis).

use eframe::egui::{self, Color32, CornerRadius, Painter, Pos2, Rect, Stroke, StrokeKind, Vec2};
use rustcast_chat::{ActivityKind, ChatBadge, ChatPlatform};
use rustcast_output::StreamPlatform;

#[derive(Debug, Clone, Copy)]
pub enum IconKind {
    Bolt,
    Monitor,
    Camera,
    Image,
    Text,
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
    Globe,
}

/// Builds the crisp 64x64 transparent white lightning-bolt application & taskbar icon
/// matching `IconKind::Bolt` (just the lightning bolt, zero background box).
pub fn build_app_bolt_icon() -> egui::IconData {
    const SIZE: u32 = 64;
    let pts: [(f32, f32); 7] = [
        (0.58, 0.08),
        (0.16, 0.55),
        (0.50, 0.55),
        (0.42, 0.92),
        (0.84, 0.45),
        (0.50, 0.45),
        (0.58, 0.08),
    ];
    let half_stroke = 0.062f32;
    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];

    for py in 0..SIZE {
        for px in 0..SIZE {
            // 4x4 supersampling for razor-sharp anti-aliased edges at 16px, 32px, and 64px
            let mut hit = 0u32;
            for sy in 0..4 {
                for sx in 0..4 {
                    let u = (px as f32 + (sx as f32 + 0.5) * 0.25) / SIZE as f32;
                    let v = (py as f32 + (sy as f32 + 0.5) * 0.25) / SIZE as f32;
                    let mut min_d2 = f32::MAX;
                    for seg in pts.windows(2) {
                        let (ax, ay) = seg[0];
                        let (bx, by) = seg[1];
                        let vx = bx - ax;
                        let vy = by - ay;
                        let len2 = vx * vx + vy * vy;
                        let t = if len2 > 1e-6 {
                            (((u - ax) * vx + (v - ay) * vy) / len2).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        let dx = u - (ax + vx * t);
                        let dy = v - (ay + vy * t);
                        min_d2 = min_d2.min(dx * dx + dy * dy);
                    }
                    if min_d2 <= half_stroke * half_stroke {
                        hit += 1;
                    }
                }
            }
            if hit > 0 {
                let idx = ((py * SIZE + px) * 4) as usize;
                let a = ((hit as f32 / 16.0) * 255.0).round() as u8;
                rgba[idx] = 248;
                rgba[idx + 1] = 248;
                rgba[idx + 2] = 250;
                rgba[idx + 3] = a;
            }
        }
    }

    egui::IconData {
        rgba,
        width: SIZE,
        height: SIZE,
    }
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
        IconKind::Text => {
            let t_stroke = Stroke::new(1.65, color);
            p.line_segment([Pos2::new(x(0.18), y(0.20)), Pos2::new(x(0.82), y(0.20))], t_stroke);
            p.line_segment([Pos2::new(x(0.50), y(0.20)), Pos2::new(x(0.50), y(0.84))], t_stroke);
            p.line_segment([Pos2::new(x(0.36), y(0.84)), Pos2::new(x(0.64), y(0.84))], stroke);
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
        IconKind::Globe => {
            let c = rect.center();
            let r = rect.width() * 0.38;
            p.circle_stroke(c, r, stroke);
            p.line_segment([Pos2::new(c.x - r, c.y), Pos2::new(c.x + r, c.y)], stroke);
            p.line_segment([Pos2::new(c.x, c.y - r), Pos2::new(c.x, c.y + r)], stroke);
        }
    }
}

/// Draws a tiny solid status indicator dot.
pub fn status_dot(ui: &mut egui::Ui, radius: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(radius * 2.4), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), radius, color);
}

/// Paints an authentic, crisp Twitch Glitch logo inside `rect`.
pub fn paint_twitch_logo(p: &Painter, rect: Rect) {
    let x = |t: f32| rect.left() + rect.width() * t;
    let y = |t: f32| rect.top() + rect.height() * t;
    let purple = Color32::from_rgb(145, 70, 255);

    // Main convex body (cut top-left and bottom-right corners)
    let body = vec![
        Pos2::new(x(0.22), y(0.06)),
        Pos2::new(x(0.92), y(0.06)),
        Pos2::new(x(0.92), y(0.62)),
        Pos2::new(x(0.70), y(0.82)),
        Pos2::new(x(0.10), y(0.82)),
        Pos2::new(x(0.10), y(0.24)),
    ];
    p.add(egui::Shape::convex_polygon(body, purple, Stroke::NONE));

    // Classic bottom-left speech tail triangle (convex!)
    let tail = vec![
        Pos2::new(x(0.28), y(0.80)),
        Pos2::new(x(0.50), y(0.80)),
        Pos2::new(x(0.28), y(0.96)),
    ];
    p.add(egui::Shape::convex_polygon(tail, purple, Stroke::NONE));

    // Inner white face cutout
    let inner = Rect::from_min_max(Pos2::new(x(0.25), y(0.19)), Pos2::new(x(0.80), y(0.65)));
    p.rect_filled(inner, CornerRadius::same(1), Color32::WHITE);

    // Two classic vertical purple Glitch eyes
    let eye_w = (rect.width() * 0.11).max(1.5);
    let eye_h = (rect.height() * 0.25).max(3.0);
    p.rect_filled(
        Rect::from_min_size(Pos2::new(x(0.42), y(0.29)), Vec2::new(eye_w, eye_h)),
        CornerRadius::ZERO,
        purple,
    );
    p.rect_filled(
        Rect::from_min_size(Pos2::new(x(0.62), y(0.29)), Vec2::new(eye_w, eye_h)),
        CornerRadius::ZERO,
        purple,
    );
}

/// Paints an authentic 3-color TikTok musical note logo inside `rect`.
pub fn paint_tiktok_logo(p: &Painter, rect: Rect) {
    // Dark rounded tile backing so the 3-color glitch note pops sharply
    p.rect_filled(rect, CornerRadius::same(4), Color32::from_rgb(10, 12, 16));
    p.rect_stroke(
        rect,
        CornerRadius::same(4),
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(254, 44, 85, 130)),
        StrokeKind::Inside,
    );

    let draw_note = |dx: f32, dy: f32, col: Color32| {
        let x = |t: f32| rect.left() + rect.width() * t + dx;
        let y = |t: f32| rect.top() + rect.height() * t + dy;
        let stroke = Stroke::new((rect.width() * 0.13).max(1.8), col);
        // Bottom loop circle
        p.circle_stroke(Pos2::new(x(0.40), y(0.68)), rect.width() * 0.15, stroke);
        // Vertical stem
        p.line_segment([Pos2::new(x(0.55), y(0.68)), Pos2::new(x(0.55), y(0.20))], stroke);
        // Top right flag curve
        let flag = vec![
            Pos2::new(x(0.55), y(0.24)),
            Pos2::new(x(0.66), y(0.36)),
            Pos2::new(x(0.80), y(0.38)),
        ];
        p.line(flag, stroke);
    };

    let off = (rect.width() * 0.055).max(0.8);
    draw_note(-off, -off * 0.7, Color32::from_rgb(37, 244, 238)); // TikTok cyan
    draw_note(off, off * 0.7, Color32::from_rgb(254, 44, 85)); // TikTok crimson
    draw_note(0.0, 0.0, Color32::WHITE);
}

/// Paints a crisp YouTube play logo inside `rect`.
pub fn paint_youtube_logo(p: &Painter, rect: Rect) {
    let tile = Rect::from_center_size(rect.center(), Vec2::new(rect.width(), rect.height() * 0.74));
    p.rect_filled(tile, CornerRadius::same(4), Color32::from_rgb(239, 35, 35));
    let x = |t: f32| tile.left() + tile.width() * t;
    let y = |t: f32| tile.top() + tile.height() * t;
    p.add(egui::Shape::convex_polygon(
        vec![
            Pos2::new(x(0.40), y(0.26)),
            Pos2::new(x(0.70), y(0.50)),
            Pos2::new(x(0.40), y(0.74)),
        ],
        Color32::WHITE,
        Stroke::NONE,
    ));
}

/// Paints a crisp Kick neon-green `K` logo inside `rect`.
pub fn paint_kick_logo(p: &Painter, rect: Rect) {
    p.rect_filled(rect, CornerRadius::same(4), Color32::from_rgb(12, 16, 12));
    p.rect_stroke(
        rect,
        CornerRadius::same(4),
        Stroke::new(1.0, Color32::from_rgb(83, 252, 24)),
        StrokeKind::Inside,
    );
    let x = |t: f32| rect.left() + rect.width() * t;
    let y = |t: f32| rect.top() + rect.height() * t;
    let stroke = Stroke::new((rect.width() * 0.16).max(2.0), Color32::from_rgb(83, 252, 24));
    p.line_segment([Pos2::new(x(0.30), y(0.20)), Pos2::new(x(0.30), y(0.80))], stroke);
    p.line_segment([Pos2::new(x(0.32), y(0.50)), Pos2::new(x(0.72), y(0.22))], stroke);
    p.line_segment([Pos2::new(x(0.32), y(0.50)), Pos2::new(x(0.72), y(0.78))], stroke);
}

/// Allocates and paints a crisp platform logo (`Twitch`, `TikTok`, `YouTube`, `Kick`, or `System`).
pub fn draw_chat_platform_logo(ui: &mut egui::Ui, platform: ChatPlatform, size: f32) {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
    let p = ui.painter();
    match platform {
        ChatPlatform::Twitch => paint_twitch_logo(p, rect),
        ChatPlatform::TikTok => paint_tiktok_logo(p, rect),
        ChatPlatform::YouTube => paint_youtube_logo(p, rect),
        ChatPlatform::Kick => paint_kick_logo(p, rect),
        ChatPlatform::System => {
            p.rect_filled(rect, CornerRadius::same(5), Color32::from_rgb(24, 24, 28));
            paint(p, rect.shrink(2.0), IconKind::Bolt, Color32::from_rgb(245, 245, 247));
        }
    }
    resp.on_hover_text(platform.label());
}

/// Allocates and paints a streaming platform logo (`Twitch`, `TikTok`, `YouTube`, `Kick`, `Custom`).
pub fn draw_stream_platform_logo(ui: &mut egui::Ui, platform: StreamPlatform, size: f32) {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
    let p = ui.painter();
    match platform {
        StreamPlatform::Twitch => paint_twitch_logo(p, rect),
        StreamPlatform::TikTok => paint_tiktok_logo(p, rect),
        StreamPlatform::YouTube => paint_youtube_logo(p, rect),
        StreamPlatform::Kick => paint_kick_logo(p, rect),
        StreamPlatform::Custom => {
            p.rect_filled(rect, CornerRadius::same(5), Color32::from_rgb(24, 24, 28));
            paint(p, rect.shrink(2.0), IconKind::Globe, Color32::from_rgb(245, 245, 247));
        }
    }
    resp.on_hover_text(platform.label());
}

/// Allocates and paints an authentic Twitch/TikTok chat role badge icon (Broadcaster, Mod, VIP, Sub, Prime, Bits).
pub fn draw_chat_badge_icon(ui: &mut egui::Ui, badge: ChatBadge, size: f32) {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
    let p = ui.painter();
    let x = |t: f32| rect.left() + rect.width() * t;
    let y = |t: f32| rect.top() + rect.height() * t;

    let (bg, tooltip) = match badge {
        ChatBadge::Broadcaster => (Color32::from_rgb(233, 25, 22), "Broadcaster"),
        ChatBadge::Moderator => (Color32::from_rgb(0, 173, 3), "Moderator"),
        ChatBadge::Vip => (Color32::from_rgb(224, 5, 185), "VIP"),
        ChatBadge::Subscriber => (Color32::from_rgb(130, 62, 235), "Subscriber"),
        ChatBadge::Founder => (Color32::from_rgb(100, 65, 165), "Founder"),
        ChatBadge::Prime => (Color32::from_rgb(0, 150, 214), "Prime Gaming"),
        ChatBadge::Bits => (Color32::from_rgb(155, 89, 255), "Cheer Bits"),
    };

    p.rect_filled(rect, CornerRadius::same(3), bg);
    let fg = Color32::WHITE;
    let st = Stroke::new(1.3, fg);

    match badge {
        ChatBadge::Broadcaster => {
            let body = Rect::from_min_max(Pos2::new(x(0.18), y(0.30)), Pos2::new(x(0.64), y(0.70)));
            p.rect_filled(body, CornerRadius::same(1), fg);
            p.add(egui::Shape::convex_polygon(
                vec![
                    Pos2::new(x(0.62), y(0.50)),
                    Pos2::new(x(0.84), y(0.32)),
                    Pos2::new(x(0.84), y(0.68)),
                ],
                fg,
                Stroke::NONE,
            ));
        }
        ChatBadge::Moderator => {
            // Classic green mod sword
            p.line_segment([Pos2::new(x(0.24), y(0.76)), Pos2::new(x(0.78), y(0.22))], Stroke::new(1.8, fg));
            p.line_segment([Pos2::new(x(0.30), y(0.56)), Pos2::new(x(0.46), y(0.72))], Stroke::new(1.5, fg));
        }
        ChatBadge::Vip => {
            // Classic pink VIP diamond
            p.add(egui::Shape::convex_polygon(
                vec![
                    Pos2::new(x(0.50), y(0.18)),
                    Pos2::new(x(0.82), y(0.50)),
                    Pos2::new(x(0.50), y(0.82)),
                    Pos2::new(x(0.18), y(0.50)),
                ],
                fg,
                Stroke::NONE,
            ));
        }
        ChatBadge::Subscriber => {
            // Classic 4-point sub star
            paint_star(p, rect.center(), rect.width() * 0.34, Color32::from_rgb(255, 226, 112));
        }
        ChatBadge::Founder | ChatBadge::Prime => {
            // 3-point crown
            let crown = vec![
                Pos2::new(x(0.18), y(0.74)),
                Pos2::new(x(0.18), y(0.34)),
                Pos2::new(x(0.36), y(0.52)),
                Pos2::new(x(0.50), y(0.24)),
                Pos2::new(x(0.64), y(0.52)),
                Pos2::new(x(0.82), y(0.34)),
                Pos2::new(x(0.82), y(0.74)),
            ];
            p.line(crown, st);
            p.line_segment([Pos2::new(x(0.18), y(0.74)), Pos2::new(x(0.82), y(0.74))], st);
        }
        ChatBadge::Bits => {
            // Bits gem pyramid
            p.add(egui::Shape::convex_polygon(
                vec![
                    Pos2::new(x(0.50), y(0.16)),
                    Pos2::new(x(0.80), y(0.62)),
                    Pos2::new(x(0.50), y(0.84)),
                    Pos2::new(x(0.20), y(0.62)),
                ],
                Color32::from_rgb(230, 248, 255),
                Stroke::NONE,
            ));
        }
    }

    resp.on_hover_text(tooltip);
}

/// Allocates and paints an authentic visual icon for Activity Feed events (Sub, Gift Sub, Bits, Raid, TikTok Gift, Follow).
pub fn draw_activity_kind_icon(ui: &mut egui::Ui, kind: ActivityKind, size: f32) {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
    let p = ui.painter();
    let x = |t: f32| rect.left() + rect.width() * t;
    let y = |t: f32| rect.top() + rect.height() * t;

    let (bg, tooltip) = match kind {
        ActivityKind::Sub => (Color32::from_rgb(130, 62, 235), "Subscriber"),
        ActivityKind::GiftSub => (Color32::from_rgb(234, 150, 20), "Gift Sub"),
        ActivityKind::Bits => (Color32::from_rgb(16, 185, 129), "Cheer Bits"),
        ActivityKind::Raid => (Color32::from_rgb(245, 158, 11), "Raid"),
        ActivityKind::Follow => (Color32::from_rgb(236, 72, 153), "New Follower"),
        ActivityKind::TikTokGift => (Color32::from_rgb(254, 44, 85), "TikTok Gift"),
        ActivityKind::TikTokLike => (Color32::from_rgb(244, 63, 94), "TikTok Like"),
        ActivityKind::System => (Color32::from_rgb(24, 24, 28), "System"),
    };

    p.rect_filled(rect, CornerRadius::same(4), bg);
    let fg = Color32::WHITE;
    let st = Stroke::new(1.3, fg);

    match kind {
        ActivityKind::Sub => {
            paint_star(p, rect.center(), rect.width() * 0.34, Color32::from_rgb(255, 232, 130));
        }
        ActivityKind::GiftSub | ActivityKind::TikTokGift => {
            // Gift box with ribbon
            let bx = Rect::from_min_max(Pos2::new(x(0.22), y(0.38)), Pos2::new(x(0.78), y(0.82)));
            p.rect_stroke(bx, 1.5, st, StrokeKind::Inside);
            p.line_segment([Pos2::new(x(0.50), y(0.38)), Pos2::new(x(0.50), y(0.82))], st);
            p.line_segment([Pos2::new(x(0.22), y(0.56)), Pos2::new(x(0.78), y(0.56))], st);
            p.circle_stroke(Pos2::new(x(0.40), y(0.28)), rect.width() * 0.09, st);
            p.circle_stroke(Pos2::new(x(0.60), y(0.28)), rect.width() * 0.09, st);
        }
        ActivityKind::Bits => {
            p.add(egui::Shape::convex_polygon(
                vec![
                    Pos2::new(x(0.50), y(0.16)),
                    Pos2::new(x(0.80), y(0.58)),
                    Pos2::new(x(0.50), y(0.84)),
                    Pos2::new(x(0.20), y(0.58)),
                ],
                fg,
                Stroke::NONE,
            ));
        }
        ActivityKind::Raid => {
            paint(p, rect.shrink(2.0), IconKind::Bolt, fg);
        }
        ActivityKind::Follow | ActivityKind::TikTokLike => {
            // Clean heart
            let r = rect.width() * 0.14;
            p.circle_filled(Pos2::new(x(0.38), y(0.38)), r, fg);
            p.circle_filled(Pos2::new(x(0.62), y(0.38)), r, fg);
            p.add(egui::Shape::convex_polygon(
                vec![
                    Pos2::new(x(0.24), y(0.44)),
                    Pos2::new(x(0.76), y(0.44)),
                    Pos2::new(x(0.50), y(0.80)),
                ],
                fg,
                Stroke::NONE,
            ));
        }
        ActivityKind::System => {
            paint(p, rect.shrink(2.0), IconKind::Bolt, Color32::from_rgb(245, 245, 247));
        }
    }

    resp.on_hover_text(tooltip);
}

fn paint_star(p: &Painter, center: Pos2, radius: f32, color: Color32) {
    // Draw a crisp 4-point sparkle star as two convex diamonds (no concave fan artifacts)
    let thin = radius * 0.34;
    let vertical = vec![
        Pos2::new(center.x, center.y - radius),
        Pos2::new(center.x + thin, center.y),
        Pos2::new(center.x, center.y + radius),
        Pos2::new(center.x - thin, center.y),
    ];
    let horizontal = vec![
        Pos2::new(center.x - radius, center.y),
        Pos2::new(center.x, center.y - thin),
        Pos2::new(center.x + radius, center.y),
        Pos2::new(center.x, center.y + thin),
    ];
    p.add(egui::Shape::convex_polygon(vertical, color, Stroke::NONE));
    p.add(egui::Shape::convex_polygon(horizontal, color, Stroke::NONE));
}
