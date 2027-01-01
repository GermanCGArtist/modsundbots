//! Embedded Claudius block-store tile renderer, thumbnail sweeper, and local web viewer.

mod export;
#[cfg(test)]
mod export_tests;
mod export_video;
mod export_web;
mod server;
mod sweep;
mod thumbs;
mod tiles;

pub use export::{
    changed_area, estimate, export, image_bytes, layout, out_of_order, pick_days, still, Area,
    Days, Estimate, ExportJob, Framing, ImageFormat, Layout, Progress, Style, Summary,
    VideoOptions, SIZES,
};
pub use export_video::{codec, quiet};
pub use server::{prune_tile_cache, serve_blocking, WebViewServer};
pub use sweep::{sweep, sweep_with_progress};
pub use tiles::{DimBounds, ProbeHit, Renderer, Res, TileOutcome, View, GHOST_DEPTH};
