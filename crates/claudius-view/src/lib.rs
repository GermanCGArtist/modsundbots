//! Embedded Claudius block-store tile renderer, thumbnail sweeper, and local web viewer.

mod server;
mod sweep;
mod thumbs;
mod tiles;

pub use server::{prune_tile_cache, serve_blocking, WebViewServer};
pub use sweep::{sweep, sweep_with_progress};
pub use tiles::{DimBounds, ProbeHit, Renderer, Res, TileOutcome, View, GHOST_DEPTH};
