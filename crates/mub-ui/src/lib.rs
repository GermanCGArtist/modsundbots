//! Theme, widgets and the context shared by the app and its tabs (the `mub-ui-*` packages).

mod ctx;
pub mod fleet_map;
pub mod format;
pub mod markdown;
pub mod theme;
pub mod version_picker;

pub mod profile_image;
pub mod window_state;

pub use ctx::{AppCtx, ToastTone};
