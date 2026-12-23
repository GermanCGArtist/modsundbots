//! The release number. The programs set it when they start, so that a new release does not rebuild every package.

use std::sync::OnceLock;

static APP: OnceLock<&'static str> = OnceLock::new();

/// Every program calls this first, with its own `CARGO_PKG_VERSION`.
pub fn set_app_version(version: &'static str) {
    let _ = APP.set(version);
}

pub fn app_version() -> &'static str {
    APP.get().copied().unwrap_or("0.0.0")
}
