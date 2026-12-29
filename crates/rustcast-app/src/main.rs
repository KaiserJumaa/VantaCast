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
mod updater;
mod widgets;

use app::RustCastApp;
use eframe::egui;

fn install_panic_logger() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let log_path = config::resolve_data_root().join("vantacast_crash.log");
        let bt = std::backtrace::Backtrace::force_capture();
        let entry = format!("=== VantaCast Panic ===\n{info}\n{bt}\n\n");
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, entry.as_bytes()));
        prev(info);
    }));
}

fn main() -> eframe::Result {
    install_panic_logger();
    updater::cleanup_old_binary();
    tracing_subscriber::fmt::init();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("VantaCast")
            .with_icon(icons::build_app_bolt_icon())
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
