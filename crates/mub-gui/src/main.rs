#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod views;

// Windows' own allocator makes many threads wait on each other while map chunks are decoded.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

pub(crate) use mub_ui as widgets;

use crate::app::MubApp;
use crate::widgets::theme;

fn main() -> eframe::Result<()> {
    mub_core::set_app_version(env!("CARGO_PKG_VERSION"));
    tracing_subscriber::fmt::init();
    let title = format!(
        "ModsUndBots v{} — Player & Bot Launcher",
        env!("CARGO_PKG_VERSION")
    );
    let window = mub_core::AppPaths::default_root()
        .ok()
        .map(|paths| widgets::window_state::WindowState::load(&paths))
        .unwrap_or_default();
    let options = eframe::NativeOptions {
        viewport: window
            .viewport()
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
