//! What the app hands to the tabs, and the tones of its messages.

use std::collections::HashMap;
use std::sync::Arc;

use egui::Color32;
use mub_core::{
    AccountStore, AppPaths, InstanceStatus, JavaInstallation, LauncherSettings, ProfileStore,
};

use crate::theme::Palette;
use crate::version_picker::VersionPickerCache;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastTone {
    Focus,
    Mr,
    Cf,
    Bot,
    Player,
    Warn,
    Meta,
    Danger,
}

impl ToastTone {
    pub fn color(self, p: &Palette) -> Color32 {
        match self {
            ToastTone::Focus => p.focus,
            ToastTone::Mr => p.mr,
            ToastTone::Cf => p.cf,
            ToastTone::Bot => p.bot,
            ToastTone::Player => p.player,
            ToastTone::Warn => p.warn,
            ToastTone::Meta => p.meta,
            ToastTone::Danger => p.danger,
        }
    }

    pub fn is_sticky(self) -> bool {
        matches!(self, ToastTone::Danger)
    }
}

/// Shared read/borrow bundle passed into extracted view modules to avoid long argument lists.
pub struct AppCtx<'a> {
    pub rt: &'a Arc<tokio::runtime::Runtime>,
    pub paths: &'a AppPaths,
    pub palette: &'a Palette,
    pub settings: &'a LauncherSettings,
    pub accounts: &'a AccountStore,
    pub profiles: &'a ProfileStore,
    pub statuses: &'a HashMap<String, InstanceStatus>,
    pub detected_javas: &'a [JavaInstallation],
    pub version_cache: &'a mut VersionPickerCache,
}
