//! What every other package here builds on: errors, paths, files, profiles and the process helpers.
//! A change in this package rebuilds nearly everything, so keep features out of it.

pub mod error;
pub mod fs_util;
pub mod http;
pub mod paths;
pub mod profile;
pub mod sidecar;
pub mod store_file;
pub mod version;
pub mod versions;
pub mod window;

pub use error::{MubError, Result};
pub use paths::{AppPaths, open_in_file_manager, open_url_in_browser, open_url_in_webview};
pub use profile::{
    ExternalReplayTarget, LauncherSettings, ModLoader, Profile, ProfileKind, ProfileStore,
    SUPPORTED_THEME_PALETTES,
};
pub use store_file::{Recovered, load_or_recover};
pub use version::app_version;
pub use versions::list_installed_client_jars;
