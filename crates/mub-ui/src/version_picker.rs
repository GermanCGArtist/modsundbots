use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use eframe::egui::{self, RichText};
use mub_core::mojang::VersionEntry;
use mub_core::{LoaderVersionInfo, ModLoader, VersionManager};
use tokio::sync::mpsc;

use crate::theme::{self, ButtonTone, Palette};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LoaderChoice {
    Vanilla,
    Fabric,
    Quilt,
    NeoForge,
    Forge,
}

impl LoaderChoice {
    pub fn label(self) -> &'static str {
        match self {
            LoaderChoice::Vanilla => "Vanilla",
            LoaderChoice::Fabric => "Fabric",
            LoaderChoice::Quilt => "Quilt",
            LoaderChoice::NeoForge => "NeoForge",
            LoaderChoice::Forge => "Forge",
        }
    }

    pub fn to_mod_loader(self, version: &str) -> ModLoader {
        let v = version.trim().to_string();
        match self {
            LoaderChoice::Vanilla => ModLoader::Vanilla,
            LoaderChoice::Fabric => ModLoader::Fabric { loader_version: v },
            LoaderChoice::Quilt => ModLoader::Quilt { loader_version: v },
            LoaderChoice::NeoForge => ModLoader::NeoForge { loader_version: v },
            LoaderChoice::Forge => ModLoader::Forge { loader_version: v },
        }
    }
}

enum VersionBgEvent {
    McVersionsLoaded(Vec<VersionEntry>),
    McVersionsError(String),
    LoaderVersionsLoaded {
        mc_version: String,
        choice: LoaderChoice,
        versions: Vec<LoaderVersionInfo>,
    },
    LoaderVersionsError {
        mc_version: String,
        choice: LoaderChoice,
        error: String,
    },
}

pub struct McPickerState<'a> {
    pub id_salt: &'a str,
    pub mc_version: &'a mut String,
    pub show_snapshots: &'a mut bool,
    pub search: &'a mut String,
}

pub struct LoaderPickerState<'a> {
    pub id_salt: &'a str,
    pub mc_version: &'a str,
    pub choice: &'a mut LoaderChoice,
    pub loader_version: &'a mut String,
    pub allow_forge_preserve: bool,
}

pub struct VersionPickerCache {
    mc_versions: Vec<VersionEntry>,
    mc_loading: bool,
    mc_loaded: bool,
    mc_error: Option<String>,

    loader_cache: HashMap<(String, LoaderChoice), Vec<LoaderVersionInfo>>,
    loader_loading: HashSet<(String, LoaderChoice)>,
    loader_errors: HashMap<(String, LoaderChoice), String>,

    tx: mpsc::UnboundedSender<VersionBgEvent>,
    rx: mpsc::UnboundedReceiver<VersionBgEvent>,
}

impl Default for VersionPickerCache {
    fn default() -> Self {
        Self::new()
    }
}

impl VersionPickerCache {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();

        Self {
            mc_versions: Vec::new(),
            mc_loading: false,
            mc_loaded: false,
            mc_error: None,
            loader_cache: HashMap::new(),
            loader_loading: HashSet::new(),
            loader_errors: HashMap::new(),
            tx,
            rx,
        }
    }

    pub fn drain(&mut self) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                VersionBgEvent::McVersionsLoaded(list) => {
                    self.mc_loading = false;
                    self.mc_loaded = true;
                    self.mc_error = None;
                    self.mc_versions = list;
                }
                VersionBgEvent::McVersionsError(e) => {
                    self.mc_loading = false;
                    self.mc_error = Some(e);
                }
                VersionBgEvent::LoaderVersionsLoaded {
                    mc_version,
                    choice,
                    versions,
                } => {
                    let key = (mc_version, choice);
                    self.loader_loading.remove(&key);
                    self.loader_errors.remove(&key);
                    self.loader_cache.insert(key, versions);
                }
                VersionBgEvent::LoaderVersionsError {
                    mc_version,
                    choice,
                    error,
                } => {
                    let key = (mc_version, choice);
                    self.loader_loading.remove(&key);
                    self.loader_errors.insert(key, error);
                }
            }
        }
    }

    pub fn ensure_mc_loaded(&mut self, rt: &Arc<tokio::runtime::Runtime>, ctx: &egui::Context) {
        if self.mc_loaded || self.mc_loading || self.mc_error.is_some() {
            return;
        }
        self.fetch_mc_versions(rt, ctx);
    }

    fn fetch_mc_versions(&mut self, rt: &Arc<tokio::runtime::Runtime>, ctx: &egui::Context) {
        self.mc_loading = true;
        self.mc_error = None;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        rt.spawn(async move {
            let vm = VersionManager::new();
            match vm.fetch_manifest().await {
                Ok(manifest) => {
                    let _ = tx.send(VersionBgEvent::McVersionsLoaded(manifest.versions));
                }
                Err(e) => {
                    let _ = tx.send(VersionBgEvent::McVersionsError(e.to_string()));
                }
            }
            ctx.request_repaint();
        });
    }

    pub fn ensure_loader_loaded(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        mc_version: &str,
        choice: LoaderChoice,
    ) {
        if matches!(choice, LoaderChoice::Vanilla | LoaderChoice::Forge) {
            return;
        }
        let mc = mc_version.trim();
        if mc.is_empty() {
            return;
        }
        let key = (mc.to_string(), choice);
        if self.loader_cache.contains_key(&key)
            || self.loader_loading.contains(&key)
            || self.loader_errors.contains_key(&key)
        {
            return;
        }
        self.fetch_loader_versions(rt, ctx, mc, choice);
    }

    fn fetch_loader_versions(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        mc_version: &str,
        choice: LoaderChoice,
    ) {
        let key = (mc_version.to_string(), choice);
        self.loader_loading.insert(key.clone());
        self.loader_errors.remove(&key);
        let mc = mc_version.to_string();
        let tx = self.tx.clone();
        let ctx = ctx.clone();

        rt.spawn(async move {
            let vm = VersionManager::new();
            let res = match choice {
                LoaderChoice::Fabric => vm.fetch_fabric_loader_versions(&mc).await,
                LoaderChoice::Quilt => vm.fetch_quilt_loaders(&mc).await,
                LoaderChoice::NeoForge => vm.fetch_neoforge_versions(&mc).await,
                LoaderChoice::Vanilla | LoaderChoice::Forge => Ok(Vec::new()),
            };
            match res {
                Ok(versions) => {
                    let _ = tx.send(VersionBgEvent::LoaderVersionsLoaded {
                        mc_version: mc,
                        choice,
                        versions,
                    });
                }
                Err(e) => {
                    let _ = tx.send(VersionBgEvent::LoaderVersionsError {
                        mc_version: mc,
                        choice,
                        error: e.to_string(),
                    });
                }
            }
            ctx.request_repaint();
        });
    }

    /// Renders the searchable live Mojang version picker with Release/Snapshot filter.
    /// Returns `true` when `mc_version` changed.
    pub fn render_mc_picker(
        &mut self,
        ui: &mut egui::Ui,
        palette: &Palette,
        rt: &Arc<tokio::runtime::Runtime>,
        state: McPickerState<'_>,
    ) -> bool {
        let mut changed = false;
        let ctx = ui.ctx().clone();
        self.ensure_mc_loaded(rt, &ctx);

        ui.horizontal_wrapped(|ui| {
            let prev = state.mc_version.clone();
            let display_lbl = if state.mc_version.is_empty() {
                "<Select MC>".to_string()
            } else {
                state.mc_version.clone()
            };

            egui::ComboBox::from_id_salt(state.id_salt)
                .selected_text(display_lbl)
                .width(160.0)
                .show_ui(ui, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(state.search)
                            .hint_text("filter version...")
                            .font(egui::FontId::monospace(11.5))
                            .desired_width(145.0),
                    );
                    ui.separator();
                    let q = state.search.trim().to_lowercase();
                    let mut count = 0usize;
                    for entry in &self.mc_versions {
                        if !*state.show_snapshots && entry.kind != "release" {
                            continue;
                        }
                        if !q.is_empty() && !entry.id.to_lowercase().contains(&q) {
                            continue;
                        }
                        let tag = if entry.kind == "release" {
                            entry.id.clone()
                        } else {
                            format!("{} ({})", entry.id, entry.kind)
                        };
                        ui.selectable_value(state.mc_version, entry.id.clone(), tag);
                        count += 1;
                        if count >= 80 {
                            break;
                        }
                    }
                    if count == 0 {
                        ui.label(
                            RichText::new("No matching versions")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                    }
                });

            theme::term_toggle(ui, palette, state.show_snapshots, "SNAPSHOTS", palette.meta);

            if self.mc_loading {
                ui.spinner();
            } else if let Some(err) = &self.mc_error {
                ui.label(
                    RichText::new(format!("Err: {err}"))
                        .monospace()
                        .size(10.5)
                        .color(palette.danger),
                );
                if theme::term_button(ui, palette, "RETRY", ButtonTone::Secondary).clicked() {
                    self.fetch_mc_versions(rt, &ctx);
                }
            }

            if *state.mc_version != prev {
                changed = true;
            }
        });

        changed
    }

    pub fn render_loader_picker(
        &mut self,
        ui: &mut egui::Ui,
        palette: &Palette,
        rt: &Arc<tokio::runtime::Runtime>,
        state: LoaderPickerState<'_>,
    ) {
        let ctx = ui.ctx().clone();
        let prev_choice = *state.choice;

        ui.horizontal_wrapped(|ui| {
            let mut choices = vec![
                LoaderChoice::Vanilla,
                LoaderChoice::Fabric,
                LoaderChoice::Quilt,
                LoaderChoice::NeoForge,
            ];
            if state.allow_forge_preserve && *state.choice == LoaderChoice::Forge {
                choices.push(LoaderChoice::Forge);
            }
            for c in choices {
                let active = *state.choice == c;
                if theme::term_button(
                    ui,
                    palette,
                    c.label(),
                    if active {
                        ButtonTone::Focus
                    } else {
                        ButtonTone::Subtle
                    },
                )
                .clicked()
                {
                    *state.choice = c;
                }
            }
        });

        if *state.choice != prev_choice {
            state.loader_version.clear();
            self.ensure_loader_loaded(rt, &ctx, state.mc_version, *state.choice);
        }

        match *state.choice {
            LoaderChoice::Vanilla => {
                ui.label(
                    RichText::new("No mod loader (pure Vanilla client).")
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
            }
            LoaderChoice::Forge => {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("FORGE VER:")
                            .monospace()
                            .size(11.0)
                            .color(palette.meta),
                    );
                    ui.add(
                        egui::TextEdit::singleline(state.loader_version)
                            .font(egui::FontId::monospace(11.5))
                            .desired_width(180.0),
                    );
                });
            }
            LoaderChoice::Fabric | LoaderChoice::Quilt | LoaderChoice::NeoForge => {
                self.ensure_loader_loaded(rt, &ctx, state.mc_version, *state.choice);
                let key = (state.mc_version.trim().to_string(), *state.choice);
                let loading = self.loader_loading.contains(&key);
                let error = self.loader_errors.get(&key).cloned();
                let versions = self.loader_cache.get(&key).cloned();

                ui.add_space(4.0);
                if loading {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(
                            RichText::new(format!(
                                "Fetching {} versions for MC {}...",
                                state.choice.label(),
                                state.mc_version
                            ))
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_dim),
                        );
                    });
                } else if let Some(err) = error {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("{} fetch failed: {err}", state.choice.label()))
                                .monospace()
                                .size(11.0)
                                .color(palette.danger),
                        );
                        if theme::term_button(ui, palette, "RETRY", ButtonTone::Warn).clicked() {
                            self.fetch_loader_versions(rt, &ctx, state.mc_version, *state.choice);
                        }
                    });
                } else if let Some(vers) = versions {
                    if vers.is_empty() {
                        ui.label(
                            RichText::new(format!(
                                "No {} builds available for MC {}. Pick another version or loader.",
                                state.choice.label(),
                                state.mc_version
                            ))
                            .monospace()
                            .size(11.0)
                            .color(palette.warn),
                        );
                    } else {
                        if state.loader_version.is_empty()
                            || !vers.iter().any(|v| v.version == *state.loader_version)
                        {
                            let preferred = vers
                                .iter()
                                .find(|v| v.stable)
                                .or_else(|| vers.first())
                                .map(|v| v.version.clone())
                                .unwrap_or_default();
                            *state.loader_version = preferred;
                        }

                        egui::ComboBox::from_id_salt(state.id_salt)
                            .selected_text(state.loader_version.as_str())
                            .width(230.0)
                            .show_ui(ui, |ui| {
                                for v in vers.iter().take(60) {
                                    let lbl = if v.stable {
                                        format!("{} (stable)", v.version)
                                    } else {
                                        v.version.clone()
                                    };
                                    ui.selectable_value(
                                        state.loader_version,
                                        v.version.clone(),
                                        lbl,
                                    );
                                }
                            });
                    }
                }
            }
        }
    }
}
