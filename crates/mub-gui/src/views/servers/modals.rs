use std::path::Path;

use eframe::egui::{self, RichText};
use mub_core::{
    PowerSignal, ProviderKind, PterodactylClient, ServerProvider, ServerProviderConfig,
};
use tokio::runtime::Runtime;

use crate::widgets::theme::{self, ButtonTone, Palette};

use super::{ConfirmKind, ServerBgEvent, ServersView};

impl ServersView {
    pub fn open_add_provider_modal(&mut self) {
        self.show_provider_modal = true;
        self.editing_provider_id = None;
        self.modal_name.clear();
        self.modal_kind = ProviderKind::Pterodactyl;
        self.modal_url.clear();
        self.modal_api_key.clear();
        self.modal_remember_key = true;
        self.modal_notes.clear();
        self.modal_testing = false;
        self.modal_test_result = None;
    }

    pub fn open_edit_provider_modal(&mut self, cfg: &ServerProviderConfig) {
        self.show_provider_modal = true;
        self.editing_provider_id = Some(cfg.id.clone());
        self.modal_name = cfg.name.clone();
        self.modal_kind = cfg.kind;
        self.modal_url = cfg.panel_url.clone();
        self.modal_api_key = cfg.saved_api_key.clone().unwrap_or_default();
        self.modal_remember_key = cfg.remember_api_key;
        self.modal_notes = cfg.notes.clone().unwrap_or_default();
        self.modal_testing = false;
        self.modal_test_result = None;
    }

    pub fn render_provider_modal(
        &mut self,
        ctx: &egui::Context,
        rt: &Runtime,
        palette: &Palette,
        store_path: &Path,
    ) {
        if !self.show_provider_modal {
            return;
        }
        let title = if self.editing_provider_id.is_some() {
            "Edit Server Provider"
        } else {
            "Add Server Provider"
        };
        let mut close = false;
        egui::Window::new(title)
            .collapsible(false)
            .resizable(false)
            .default_width(420.0)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new("Name")
                        .monospace()
                        .size(11.0)
                        .color(palette.meta),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.modal_name)
                        .hint_text("e.g. WiseHosting SMP")
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Type")
                        .monospace()
                        .size(11.0)
                        .color(palette.meta),
                );
                ui.horizontal(|ui| {
                    ui.selectable_value(
                        &mut self.modal_kind,
                        ProviderKind::Pterodactyl,
                        "Pterodactyl API",
                    );
                    ui.selectable_value(
                        &mut self.modal_kind,
                        ProviderKind::Bookmark,
                        "Browser Bookmark",
                    );
                });
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Panel URL")
                        .monospace()
                        .size(11.0)
                        .color(palette.meta),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.modal_url)
                        .hint_text("https://panel.wisehosting.com")
                        .desired_width(f32::INFINITY),
                );

                if self.modal_kind.supports_api() {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Client API Key (ptlc_...)")
                            .monospace()
                            .size(11.0)
                            .color(palette.meta),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.modal_api_key)
                            .password(true)
                            .hint_text("Account -> API Credentials")
                            .desired_width(f32::INFINITY),
                    );
                    ui.checkbox(
                        &mut self.modal_remember_key,
                        "Remember API key in server_providers.json",
                    );
                }

                ui.add_space(4.0);
                ui.label(
                    RichText::new("Notes (optional)")
                        .monospace()
                        .size(11.0)
                        .color(palette.meta),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.modal_notes).desired_width(f32::INFINITY),
                );

                if let Some((ok, msg)) = &self.modal_test_result {
                    ui.add_space(4.0);
                    ui.label(RichText::new(msg).monospace().size(11.0).color(if *ok {
                        palette.bot
                    } else {
                        palette.danger
                    }));
                }

                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if self.modal_kind.supports_api() {
                        let label = if self.modal_testing {
                            "TESTING..."
                        } else {
                            "TEST CONNECTION"
                        };
                        if theme::term_button(ui, palette, label, ButtonTone::Secondary).clicked()
                            && !self.modal_testing
                        {
                            match PterodactylClient::new(&self.modal_url, &self.modal_api_key) {
                                Ok(client) => {
                                    self.modal_testing = true;
                                    self.modal_test_result = None;
                                    let tx = self.bg_tx.clone();
                                    rt.spawn(async move {
                                        match client.list_servers().await {
                                            Ok(servers) => {
                                                let _ = tx.send(ServerBgEvent::TestConnectionOk {
                                                    count: servers.len(),
                                                });
                                            }
                                            Err(e) => {
                                                let _ = tx.send(ServerBgEvent::ActionError {
                                                    message: e.to_string(),
                                                });
                                            }
                                        }
                                    });
                                }
                                Err(e) => {
                                    self.modal_test_result = Some((false, e.to_string()));
                                }
                            }
                        }
                    }

                    if theme::term_button(ui, palette, "SAVE", ButtonTone::Cta).clicked() {
                        if self.modal_name.trim().is_empty() {
                            self.modal_test_result =
                                Some((false, "Provider name is required.".to_string()));
                        } else {
                            match ServerProviderConfig::new(
                                self.modal_name.clone(),
                                self.modal_kind,
                                self.modal_url.clone(),
                                self.modal_remember_key,
                                Some(self.modal_api_key.clone()),
                                Some(self.modal_notes.clone()),
                            ) {
                                Ok(mut cfg) => {
                                    if let Some(existing_id) = &self.editing_provider_id {
                                        cfg.id = existing_id.clone();
                                    }
                                    if !self.modal_remember_key
                                        && !self.modal_api_key.trim().is_empty()
                                    {
                                        self.session_keys.insert(
                                            cfg.id.clone(),
                                            self.modal_api_key.trim().to_string(),
                                        );
                                    }
                                    let id = cfg.id.clone();
                                    let supports_api = cfg.kind.supports_api();
                                    self.store.upsert(cfg);
                                    self.save_store(store_path);
                                    self.selected_provider_id = Some(id.clone());
                                    close = true;
                                    if supports_api {
                                        self.refresh_servers(rt, id);
                                    }
                                }
                                Err(e) => {
                                    self.modal_test_result = Some((false, e.to_string()));
                                }
                            }
                        }
                    }

                    if theme::term_button(ui, palette, "CANCEL", ButtonTone::Secondary).clicked() {
                        close = true;
                    }
                });
            });
        if close {
            self.show_provider_modal = false;
        }
    }

    pub fn render_confirm_modal(
        &mut self,
        ctx: &egui::Context,
        rt: &Runtime,
        palette: &Palette,
        store_path: &Path,
    ) {
        let Some(kind) = self.confirm_modal.take() else {
            return;
        };
        let mut keep = true;
        let (title, body, confirm_label) = match &kind {
            ConfirmKind::KillServer { server_name, .. } => (
                "Confirm Force Kill",
                format!("Force-kill '{server_name}'? This can corrupt unsaved world chunks."),
                "KILL SERVER",
            ),
            ConfirmKind::DeleteFile { name, .. } => (
                "Confirm Delete File",
                format!("Permanently delete '{name}' from the remote server?"),
                "DELETE",
            ),
            ConfirmKind::RestoreBackup { backup_name, .. } => (
                "Confirm Restore Backup",
                format!("Restore backup '{backup_name}'? Current server files may be overwritten."),
                "RESTORE",
            ),
            ConfirmKind::DeleteBackup { backup_name, .. } => (
                "Confirm Delete Backup",
                format!("Permanently delete backup '{backup_name}'?"),
                "DELETE",
            ),
            ConfirmKind::RemoveProvider { provider_name, .. } => (
                "Confirm Remove Provider",
                format!("Remove saved provider '{provider_name}' from ModsUndBots?"),
                "REMOVE",
            ),
        };

        egui::Window::new(title)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(RichText::new(body).monospace().color(palette.ink));
                if matches!(kind, ConfirmKind::RestoreBackup { .. }) {
                    ui.checkbox(
                        &mut self.restore_truncate,
                        "Delete all existing files before restoring (truncate)",
                    );
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if theme::term_button(ui, palette, confirm_label, ButtonTone::Danger).clicked()
                    {
                        match &kind {
                            ConfirmKind::KillServer {
                                provider_id,
                                server_id,
                                ..
                            } => {
                                self.send_power(
                                    rt,
                                    provider_id.clone(),
                                    server_id.clone(),
                                    PowerSignal::Kill,
                                );
                            }
                            ConfirmKind::DeleteFile {
                                provider_id,
                                server_id,
                                root,
                                name,
                            } => {
                                if let Ok(client) = self.resolve_client(provider_id) {
                                    let sid = server_id.clone();
                                    let root = root.clone();
                                    let files = vec![name.clone()];
                                    let tx = self.bg_tx.clone();
                                    rt.spawn(async move {
                                        match client.delete_files(&sid, &root, &files).await {
                                            Ok(()) => {
                                                let _ = tx.send(ServerBgEvent::ActionOk {
                                                    message: "Deleted remote item.".to_string(),
                                                    refresh_resources: false,
                                                    refresh_files: true,
                                                    refresh_backups: false,
                                                });
                                            }
                                            Err(e) => {
                                                let _ = tx.send(ServerBgEvent::ActionError {
                                                    message: e.to_string(),
                                                });
                                            }
                                        }
                                    });
                                }
                            }
                            ConfirmKind::RestoreBackup {
                                provider_id,
                                server_id,
                                backup_uuid,
                                ..
                            } => {
                                if let Ok(client) = self.resolve_client(provider_id) {
                                    let sid = server_id.clone();
                                    let uuid = backup_uuid.clone();
                                    let truncate = self.restore_truncate;
                                    let tx = self.bg_tx.clone();
                                    rt.spawn(async move {
                                        match client.restore_backup(&sid, &uuid, truncate).await {
                                            Ok(()) => {
                                                let _ = tx.send(ServerBgEvent::ActionOk {
                                                    message: "Backup restore started.".to_string(),
                                                    refresh_resources: true,
                                                    refresh_files: false,
                                                    refresh_backups: true,
                                                });
                                            }
                                            Err(e) => {
                                                let _ = tx.send(ServerBgEvent::ActionError {
                                                    message: e.to_string(),
                                                });
                                            }
                                        }
                                    });
                                }
                            }
                            ConfirmKind::DeleteBackup {
                                provider_id,
                                server_id,
                                backup_uuid,
                                ..
                            } => {
                                if let Ok(client) = self.resolve_client(provider_id) {
                                    let sid = server_id.clone();
                                    let uuid = backup_uuid.clone();
                                    let tx = self.bg_tx.clone();
                                    rt.spawn(async move {
                                        match client.delete_backup(&sid, &uuid).await {
                                            Ok(()) => {
                                                let _ = tx.send(ServerBgEvent::ActionOk {
                                                    message: "Backup deleted.".to_string(),
                                                    refresh_resources: false,
                                                    refresh_files: false,
                                                    refresh_backups: true,
                                                });
                                            }
                                            Err(e) => {
                                                let _ = tx.send(ServerBgEvent::ActionError {
                                                    message: e.to_string(),
                                                });
                                            }
                                        }
                                    });
                                }
                            }
                            ConfirmKind::RemoveProvider { provider_id, .. } => {
                                self.store.remove(provider_id);
                                self.save_store(store_path);
                                self.session_keys.remove(provider_id);
                                if self.selected_provider_id.as_deref()
                                    == Some(provider_id.as_str())
                                {
                                    self.selected_provider_id =
                                        self.store.providers.first().map(|p| p.id.clone());
                                    self.selected_server_id = None;
                                    self.servers.clear();
                                    self.resources = None;
                                    self.disconnect_console();
                                }
                            }
                        }
                        keep = false;
                    }
                    if theme::term_button(ui, palette, "CANCEL", ButtonTone::Secondary).clicked() {
                        keep = false;
                    }
                });
            });

        if keep {
            self.confirm_modal = Some(kind);
        }
    }
}
