use eframe::egui::{self, RichText};
use mub_core::ServerProvider;
use tokio::runtime::Runtime;

use crate::widgets::format::format_bytes;
use crate::widgets::theme::{self, ButtonTone, Palette};

use super::{ConfirmKind, ServerBgEvent, ServersView};

impl ServersView {
    pub fn refresh_backups(&mut self, rt: &Runtime) {
        let (Some(pid), Some(sid)) = (
            self.selected_provider_id.clone(),
            self.selected_server_id.clone(),
        ) else {
            return;
        };
        let Ok(client) = self.resolve_client(&pid) else {
            return;
        };
        self.loading_backups = true;
        let tx = self.bg_tx.clone();
        rt.spawn(async move {
            match client.list_backups(&sid).await {
                Ok(backups) => {
                    let _ = tx.send(ServerBgEvent::BackupsLoaded { backups });
                }
                Err(e) => {
                    let _ = tx.send(ServerBgEvent::ActionError {
                        message: e.to_string(),
                    });
                }
            }
        });
    }

    pub fn ui_backups(
        &mut self,
        ui: &mut egui::Ui,
        rt: &Runtime,
        palette: &Palette,
        provider_id: &str,
        server_id: &str,
    ) {
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.new_backup_name)
                    .hint_text("Optional backup name")
                    .desired_width(200.0),
            );
            ui.checkbox(&mut self.new_backup_locked, "Locked");
            if theme::term_button(ui, palette, "CREATE BACKUP", ButtonTone::Cta).clicked()
                && let Ok(client) = self.resolve_client(provider_id)
            {
                let name = {
                    let t = self.new_backup_name.trim();
                    (!t.is_empty()).then(|| t.to_string())
                };
                let locked = self.new_backup_locked;
                let sid = server_id.to_string();
                let tx = self.bg_tx.clone();
                rt.spawn(async move {
                    match client.create_backup(&sid, name.as_deref(), locked).await {
                        Ok(b) => {
                            let _ = tx.send(ServerBgEvent::ActionOk {
                                message: format!("Started backup '{}'.", b.name),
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
                self.new_backup_name.clear();
            }
            if theme::term_button(ui, palette, "REFRESH", ButtonTone::Secondary).clicked() {
                self.refresh_backups(rt);
            }
        });

        ui.add_space(6.0);
        if self.loading_backups {
            ui.label(
                RichText::new("Loading backups...")
                    .monospace()
                    .color(palette.meta),
            );
            return;
        }
        if self.backups.is_empty() {
            ui.label(
                RichText::new("No backups found.")
                    .monospace()
                    .color(palette.ink_dim),
            );
            return;
        }

        let backups = self.backups.clone();
        egui::ScrollArea::vertical().show(ui, |ui| {
            for b in backups {
                ui.horizontal(|ui| {
                    let badge = if b.is_successful { "[OK]" } else { "[...]" };
                    ui.label(RichText::new(badge).monospace().size(11.0).color(
                        if b.is_successful {
                            palette.bot
                        } else {
                            palette.warn
                        },
                    ));
                    ui.label(
                        RichText::new(&b.name)
                            .monospace()
                            .size(11.0)
                            .color(palette.ink),
                    );
                    ui.label(
                        RichText::new(format_bytes(b.bytes))
                            .monospace()
                            .size(10.0)
                            .color(palette.meta),
                    );
                    if b.is_locked {
                        ui.label(
                            RichText::new("LOCKED")
                                .monospace()
                                .size(10.0)
                                .color(palette.warn),
                        );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::term_button(ui, palette, "DEL", ButtonTone::Danger).clicked() {
                            self.confirm_modal = Some(ConfirmKind::DeleteBackup {
                                provider_id: provider_id.to_string(),
                                server_id: server_id.to_string(),
                                backup_uuid: b.uuid.clone(),
                                backup_name: b.name.clone(),
                            });
                        }
                        if b.is_successful
                            && theme::term_button(ui, palette, "RESTORE", ButtonTone::Warn)
                                .clicked()
                        {
                            self.confirm_modal = Some(ConfirmKind::RestoreBackup {
                                provider_id: provider_id.to_string(),
                                server_id: server_id.to_string(),
                                backup_uuid: b.uuid.clone(),
                                backup_name: b.name.clone(),
                            });
                        }
                        if b.is_successful
                            && theme::term_button(ui, palette, "DL", ButtonTone::Secondary)
                                .clicked()
                            && let Ok(client) = self.resolve_client(provider_id)
                        {
                            let sid = server_id.to_string();
                            let uuid = b.uuid.clone();
                            let tx = self.bg_tx.clone();
                            rt.spawn(async move {
                                match client.backup_download_url(&sid, &uuid).await {
                                    Ok(url) => {
                                        let _ = tx.send(ServerBgEvent::OpenUrl(url));
                                    }
                                    Err(e) => {
                                        let _ = tx.send(ServerBgEvent::ActionError {
                                            message: e.to_string(),
                                        });
                                    }
                                }
                            });
                        }
                    });
                });
            }
        });
    }
}
