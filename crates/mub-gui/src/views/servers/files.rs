use eframe::egui::{self, RichText};
use mub_core::{ServerProvider, join_panel_path, parent_panel_path};
use tokio::runtime::Runtime;

use crate::widgets::format::format_bytes;
use crate::widgets::theme::{self, ButtonTone, Palette};

use super::{ConfirmKind, ServerBgEvent, ServersView};

impl ServersView {
    pub fn refresh_files(&mut self, rt: &Runtime) {
        let (Some(pid), Some(sid)) = (
            self.selected_provider_id.clone(),
            self.selected_server_id.clone(),
        ) else {
            return;
        };
        let Ok(client) = self.resolve_client(&pid) else {
            return;
        };
        let dir = self.current_dir.clone();
        self.loading_files = true;
        let tx = self.bg_tx.clone();
        rt.spawn(async move {
            match client.list_files(&sid, &dir).await {
                Ok(entries) => {
                    let _ = tx.send(ServerBgEvent::FilesLoaded { dir, entries });
                }
                Err(e) => {
                    let _ = tx.send(ServerBgEvent::ActionError {
                        message: e.to_string(),
                    });
                }
            }
        });
    }

    pub fn ui_files(
        &mut self,
        ui: &mut egui::Ui,
        rt: &Runtime,
        palette: &Palette,
        provider_id: &str,
        server_id: &str,
    ) {
        ui.horizontal(|ui| {
            if theme::term_button(ui, palette, "..", ButtonTone::Secondary).clicked()
                && self.current_dir != "/"
            {
                self.current_dir = parent_panel_path(&self.current_dir);
                self.refresh_files(rt);
            }
            ui.label(
                RichText::new(&self.current_dir)
                    .monospace()
                    .strong()
                    .color(palette.focus),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::term_button(ui, palette, "REFRESH", ButtonTone::Secondary).clicked() {
                    self.refresh_files(rt);
                }
                if theme::term_button(ui, palette, "+ FOLDER", ButtonTone::Secondary).clicked() {
                    self.show_new_folder = !self.show_new_folder;
                }
            });
        });

        if self.show_new_folder {
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.new_folder_name)
                        .hint_text("folder name")
                        .desired_width(180.0),
                );
                if theme::term_button(ui, palette, "CREATE", ButtonTone::Cta).clicked()
                    && !self.new_folder_name.trim().is_empty()
                {
                    let name = self.new_folder_name.trim().to_string();
                    let root = self.current_dir.clone();
                    let sid = server_id.to_string();
                    if let Ok(client) = self.resolve_client(provider_id) {
                        let tx = self.bg_tx.clone();
                        rt.spawn(async move {
                            match client.create_folder(&sid, &root, &name).await {
                                Ok(()) => {
                                    let _ = tx.send(ServerBgEvent::ActionOk {
                                        message: format!("Created folder '{name}'."),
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
                    self.new_folder_name.clear();
                    self.show_new_folder = false;
                }
            });
        }

        ui.add_space(4.0);
        if self.loading_files {
            ui.label(
                RichText::new("Loading files...")
                    .monospace()
                    .color(palette.meta),
            );
            return;
        }

        let entries = self.files.clone();
        let current_dir = self.current_dir.clone();
        egui::ScrollArea::vertical().show(ui, |ui| {
            for e in entries {
                ui.horizontal(|ui| {
                    let tag = if e.is_file { "[F]" } else { "[D]" };
                    ui.label(
                        RichText::new(tag)
                            .monospace()
                            .size(11.0)
                            .color(if e.is_file {
                                palette.meta
                            } else {
                                palette.focus
                            }),
                    );
                    if ui
                        .selectable_label(false, RichText::new(&e.name).monospace().size(11.0))
                        .clicked()
                    {
                        let full_path = join_panel_path(&current_dir, &e.name);
                        if e.is_file {
                            if let Ok(client) = self.resolve_client(provider_id) {
                                let sid = server_id.to_string();
                                let tx = self.bg_tx.clone();
                                rt.spawn(async move {
                                    match client.read_file(&sid, &full_path).await {
                                        Ok(content) => {
                                            let _ = tx.send(ServerBgEvent::FileRead {
                                                path: full_path,
                                                content,
                                            });
                                        }
                                        Err(err) => {
                                            let _ = tx.send(ServerBgEvent::ActionError {
                                                message: err.to_string(),
                                            });
                                        }
                                    }
                                });
                            }
                        } else {
                            self.current_dir = full_path;
                            self.refresh_files(rt);
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::term_button(ui, palette, "DEL", ButtonTone::Danger).clicked() {
                            self.confirm_modal = Some(ConfirmKind::DeleteFile {
                                provider_id: provider_id.to_string(),
                                server_id: server_id.to_string(),
                                root: current_dir.clone(),
                                name: e.name.clone(),
                            });
                        }
                        if e.is_file
                            && theme::term_button(ui, palette, "DL", ButtonTone::Secondary)
                                .clicked()
                            && let Ok(client) = self.resolve_client(provider_id)
                        {
                            let sid = server_id.to_string();
                            let full_path = join_panel_path(&current_dir, &e.name);
                            let tx = self.bg_tx.clone();
                            rt.spawn(async move {
                                match client.file_download_url(&sid, &full_path).await {
                                    Ok(url) => {
                                        let _ = tx.send(ServerBgEvent::OpenUrl(url));
                                    }
                                    Err(err) => {
                                        let _ = tx.send(ServerBgEvent::ActionError {
                                            message: err.to_string(),
                                        });
                                    }
                                }
                            });
                        }
                        if e.is_file {
                            ui.label(
                                RichText::new(format_bytes(e.size))
                                    .monospace()
                                    .size(10.0)
                                    .color(palette.ink_dim),
                            );
                        }
                    });
                });
            }
        });
    }

    pub fn render_file_editor_modal(
        &mut self,
        ctx: &egui::Context,
        rt: &Runtime,
        palette: &Palette,
    ) {
        let Some(path) = self.editor_path.clone() else {
            return;
        };
        let mut close = false;
        egui::Window::new(format!("Edit: {path}"))
            .default_width(640.0)
            .default_height(460.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(380.0)
                    .show(ui, |ui| {
                        let resp = ui.add(
                            egui::TextEdit::multiline(&mut self.editor_content)
                                .font(egui::TextStyle::Monospace)
                                .desired_width(f32::INFINITY)
                                .desired_rows(20),
                        );
                        if resp.changed() {
                            self.editor_dirty = true;
                        }
                    });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if theme::term_button(ui, palette, "SAVE", ButtonTone::Cta).clicked()
                        && let (Some(pid), Some(sid)) = (
                            self.selected_provider_id.clone(),
                            self.selected_server_id.clone(),
                        )
                        && let Ok(client) = self.resolve_client(&pid)
                    {
                        let content = self.editor_content.clone();
                        let save_path = path.clone();
                        let tx = self.bg_tx.clone();
                        rt.spawn(async move {
                            match client.write_file(&sid, &save_path, &content).await {
                                Ok(()) => {
                                    let _ = tx.send(ServerBgEvent::ActionOk {
                                        message: format!("Saved {save_path}."),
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
                        self.editor_dirty = false;
                    }
                    if theme::term_button(ui, palette, "CLOSE", ButtonTone::Secondary).clicked() {
                        close = true;
                    }
                });
            });
        if close {
            self.editor_path = None;
            self.editor_content.clear();
            self.editor_dirty = false;
        }
    }
}
