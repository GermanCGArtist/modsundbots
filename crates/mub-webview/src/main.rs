#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;

use clap::Parser;
use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoop},
    window::WindowBuilder,
};
use wry::{WebContext, WebViewBuilder};

#[derive(Parser, Debug)]
#[command(
    name = "mub-webview",
    about = "Minimal companion panel browser window for ModsUndBots"
)]
struct Args {
    /// Target panel URL (must start with http:// or https://)
    #[arg(long)]
    url: String,

    /// Window title
    #[arg(long, default_value = "ModsUndBots — Server Panel")]
    title: String,

    /// Persistent webview profile/cookie directory
    #[arg(long)]
    data_dir: Option<PathBuf>,
}

fn validate_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("https://") && !lower.starts_with("http://") {
        return Err(format!(
            "Unsupported URL scheme in '{trimmed}'; expected http:// or https://"
        ));
    }
    Ok(trimmed.to_string())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let url = validate_url(&args.url)?;

    if let Some(dir) = &args.data_dir {
        let _ = std::fs::create_dir_all(dir);
    }

    let event_loop = EventLoop::new();
    let window = WindowBuilder::new()
        .with_title(&args.title)
        .with_inner_size(LogicalSize::new(1280.0, 820.0))
        .with_min_inner_size(LogicalSize::new(640.0, 480.0))
        .build(&event_loop)?;

    let mut web_context = WebContext::new(args.data_dir);
    let _webview = WebViewBuilder::with_web_context(&mut web_context)
        .with_url(&url)
        .with_devtools(cfg!(debug_assertions))
        .build(&window)?;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        if let Event::WindowEvent {
            event: WindowEvent::CloseRequested,
            ..
        } = event
        {
            *control_flow = ControlFlow::Exit;
        }
    });
}
