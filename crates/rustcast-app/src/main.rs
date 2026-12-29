#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod alerts;
mod app;
mod chat_overlay;
mod config;
mod connect;
mod history;
mod hotkeys;
mod icons;
mod layout;
mod motion;
mod privacy;
mod theme;
mod widgets;

use app::RustCastApp;
use eframe::egui;

fn main() -> eframe::Result {
    tracing_subscriber::fmt::init();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("VantaCast")
            .with_inner_size([1360.0, 820.0])
            .with_min_inner_size([960.0, 600.0]),
        multisampling: 0,
        depth_buffer: 0,
        stencil_buffer: 0,
        ..Default::default()
    };

    eframe::run_native(
        "VantaCast",
        options,
        Box::new(|cc| Ok(Box::new(RustCastApp::new(cc)))),
    )
}
