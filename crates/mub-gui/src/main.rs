#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod views;
mod widgets;

use eframe::egui;

use crate::app::MubApp;
use crate::widgets::theme;

fn main() -> eframe::Result<()> {
    tracing_subscriber::fmt::init();
    let title = format!(
        "ModsUndBots v{} — Player & Bot Launcher",
        env!("CARGO_PKG_VERSION")
    );
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([980.0, 640.0])
            .with_title(title)
            .with_icon(theme::build_window_icon()),
        ..Default::default()
    };
    eframe::run_native(
        "ModsUndBots",
        options,
        Box::new(|cc| Ok(Box::new(MubApp::new(cc)))),
    )
}
