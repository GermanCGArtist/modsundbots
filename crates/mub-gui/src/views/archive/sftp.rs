use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use chrono::{Local, TimeZone};
use eframe::egui::{self, RichText};
use mub_core::{
    AppPaths, HostKeyPolicy, KnownHostEntry, MubError, SftpArchiveMode, SftpAuthKind, SftpClient,
    SftpCredentials, SftpEntry, SftpKnownHostsStore, SftpProgressEvent, SftpServerConfig,
    SftpServerStore, detect_archive_mode, download_and_archive_from_sftp, download_remote_entries,
    parent_remote_path, suggest_next_snapshot_label,
};
use tokio::sync::mpsc;

use super::{ArchiveAction, ArchiveBgEvent, ArchiveViewState, FolderPickTarget};
use crate::app::ToastTone;
use crate::widgets::format::format_bytes;
use crate::widgets::theme::{self, ButtonTone, Palette};

#[derive(Debug, Clone)]
pub struct HostKeyPromptState {
    pub host: String,
    pub port: u16,
    pub algorithm: String,
    pub fingerprint: String,
    pub expected_fingerprint: Option<String>,
}

pub struct SftpViewState {
    pub server_store: SftpServerStore,
    pub known_hosts: SftpKnownHostsStore,
    pub selected_server_id: Option<String>,
    pub last_synced_repo_id: Option<String>,

    pub session_password: String,
    pub session_passphrase: String,

    pub connecting: bool,
    pub client: Option<Arc<SftpClient>>,
    pub connected_server_id: Option<String>,

    pub current_path: String,
    pub path_input: String,
    pub entries: Vec<SftpEntry>,
    pub loading_dir: bool,
    pub filter: String,
    pub selected_paths: HashSet<String>,

    // Add / Edit server modal
    pub show_server_modal: bool,
    pub editing_server_id: Option<String>,
    pub form_name: String,
    pub form_host: String,
    pub form_port: String,
    pub form_username: String,
    pub form_auth_kind: SftpAuthKind,
    pub form_remember_password: bool,
    pub form_password: String,
    pub form_key_path: String,
    pub form_default_path: String,
    pub form_show_password: bool,

    // TOFU host key prompt modal
    pub host_key_prompt: Option<HostKeyPromptState>,

    // Smart "Download & Archive" confirmation modal
    pub show_archive_modal: bool,
    pub archive_single_mode: bool,
    pub archive_label_input: String,
    pub archive_selected_paths: Vec<String>,
}

impl SftpViewState {
    pub fn new(paths: &AppPaths) -> Self {
        let server_store = SftpServerStore::load(&paths.sftp_servers_file()).unwrap_or_default();
        let known_hosts =
            SftpKnownHostsStore::load(&paths.sftp_known_hosts_file()).unwrap_or_default();
        let selected_server_id = server_store.servers.first().map(|s| s.id.clone());
        Self {
            server_store,
            known_hosts,
            selected_server_id,
            last_synced_repo_id: None,
            session_password: String::new(),
            session_passphrase: String::new(),
            connecting: false,
            client: None,
            connected_server_id: None,
            current_path: "/".to_string(),
            path_input: "/".to_string(),
            entries: Vec::new(),
            loading_dir: false,
            filter: String::new(),
            selected_paths: HashSet::new(),
            show_server_modal: false,
            editing_server_id: None,
            form_name: String::new(),
            form_host: String::new(),
            form_port: "22".to_string(),
            form_username: String::new(),
            form_auth_kind: SftpAuthKind::Password,
            form_remember_password: false,
            form_password: String::new(),
            form_key_path: String::new(),
            form_default_path: "/".to_string(),
            form_show_password: false,
            host_key_prompt: None,
            show_archive_modal: false,
            archive_single_mode: true,
            archive_label_input: String::new(),
            archive_selected_paths: Vec::new(),
        }
    }

    pub fn selected_server(&self) -> Option<&SftpServerConfig> {
        self.selected_server_id
            .as_deref()
            .and_then(|id| self.server_store.get(id))
    }

    pub fn open_new_server_modal(&mut self) {
        self.editing_server_id = None;
        self.form_name.clear();
        self.form_host.clear();
        self.form_port = "22".to_string();
        self.form_username.clear();
        self.form_auth_kind = SftpAuthKind::Password;
        self.form_remember_password = false;
        self.form_password.clear();
        self.form_key_path.clear();
        self.form_default_path = "/".to_string();
        self.form_show_password = false;
        self.show_server_modal = true;
    }

    pub fn open_edit_server_modal(&mut self, cfg: &SftpServerConfig) {
        self.editing_server_id = Some(cfg.id.clone());
        self.form_name = cfg.name.clone();
        self.form_host = cfg.host.clone();
        self.form_port = cfg.port.to_string();
        self.form_username = cfg.username.clone();
        self.form_auth_kind = cfg.auth_kind;
        self.form_remember_password = cfg.remember_password;
        self.form_password = cfg.saved_password.clone().unwrap_or_default();
        self.form_key_path = cfg
            .key_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        self.form_default_path = cfg.default_remote_path.clone();
        self.form_show_password = false;
        self.show_server_modal = true;
    }

    fn build_credentials(&self, server: &SftpServerConfig) -> Result<SftpCredentials, String> {
        match server.auth_kind {
            SftpAuthKind::Password => {
                let pw = if !self.session_password.is_empty() {
                    self.session_password.clone()
                } else if let Some(ref saved) = server.saved_password {
                    saved.clone()
                } else {
                    return Err("Enter password before connecting.".into());
                };
                Ok(SftpCredentials::Password(pw))
            }
            SftpAuthKind::KeyFile => {
                let Some(ref path) = server.key_path else {
                    return Err("Configure an SSH private key path on this server profile.".into());
                };
                let pass = if self.session_passphrase.trim().is_empty() {
                    None
                } else {
                    Some(self.session_passphrase.clone())
                };
                Ok(SftpCredentials::KeyFile {
                    path: path.clone(),
                    passphrase: pass,
                })
            }
        }
    }
}

fn format_unix_mtime(mtime: Option<i64>) -> String {
    let Some(ts) = mtime else {
        return "—".to_string();
    };
    Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "—".to_string())
}

impl ArchiveViewState {
    pub(super) fn spawn_sftp_connect(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        server: SftpServerConfig,
        initial_path_override: Option<String>,
        policy: HostKeyPolicy,
    ) {
        let creds = match self.sftp.build_credentials(&server) {
            Ok(c) => c,
            Err(msg) => {
                self.push_log(format!("SFTP: {msg}"));
                return;
            }
        };

        if let Some(old) = self.sftp.client.take() {
            rt.spawn(async move {
                let _ = old.disconnect().await;
            });
        }

        self.sftp.connecting = true;
        self.sftp.connected_server_id = None;
        self.sftp.entries.clear();
        self.sftp.selected_paths.clear();

        let start_path = initial_path_override
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| server.default_remote_path.clone());

        let tx = self.tx.clone();
        let ctx_c = ctx.clone();
        self.push_log(format!(
            "SFTP: connecting to {}@{}:{}...",
            server.username, server.host, server.port
        ));

        rt.spawn(async move {
            match SftpClient::connect(&server.host, server.port, &server.username, creds, policy)
                .await
            {
                Ok(client) => {
                    let client = Arc::new(client);
                    let resolved_path = match client.canonicalize(&start_path).await {
                        Ok(p) => p,
                        Err(_) => match client.canonicalize(".").await {
                            Ok(p) => p,
                            Err(_) => "/".to_string(),
                        },
                    };
                    let entries_res = client.list_dir(&resolved_path).await;
                    let _ = tx.send(ArchiveBgEvent::SftpConnected {
                        server_id: server.id,
                        client,
                        path: resolved_path,
                        entries: entries_res.map_err(|e| e.to_string()),
                    });
                }
                Err(MubError::SftpHostKeyUnknown {
                    host,
                    port,
                    algorithm,
                    fingerprint,
                }) => {
                    let _ = tx.send(ArchiveBgEvent::SftpHostKeyPrompt(HostKeyPromptState {
                        host,
                        port,
                        algorithm,
                        fingerprint,
                        expected_fingerprint: None,
                    }));
                }
                Err(MubError::SftpHostKeyMismatch {
                    host,
                    port,
                    algorithm,
                    expected_fingerprint,
                    actual_fingerprint,
                }) => {
                    let _ = tx.send(ArchiveBgEvent::SftpHostKeyPrompt(HostKeyPromptState {
                        host,
                        port,
                        algorithm,
                        fingerprint: actual_fingerprint,
                        expected_fingerprint: Some(expected_fingerprint),
                    }));
                }
                Err(err) => {
                    let _ = tx.send(ArchiveBgEvent::SftpError(err.to_string()));
                }
            }
            ctx_c.request_repaint();
        });
    }

    pub(super) fn spawn_sftp_list_dir(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        path: String,
    ) {
        let Some(client) = self.sftp.client.clone() else {
            return;
        };
        self.sftp.loading_dir = true;
        let tx = self.tx.clone();
        let ctx_c = ctx.clone();
        rt.spawn(async move {
            let target = match client.canonicalize(&path).await {
                Ok(c) => c,
                Err(_) => path,
            };
            let res = client.list_dir(&target).await;
            let _ = tx.send(ArchiveBgEvent::SftpDirLoaded {
                path: target,
                result: res.map_err(|e| e.to_string()),
            });
            ctx_c.request_repaint();
        });
    }

    pub(super) fn spawn_sftp_download_to_folder(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        dest_dir: PathBuf,
    ) {
        let Some(client) = self.sftp.client.clone() else {
            self.push_log("SFTP: not connected.");
            return;
        };
        let mut paths_vec: Vec<String> = self.sftp.selected_paths.iter().cloned().collect();
        paths_vec.sort();
        if paths_vec.is_empty() {
            return;
        }

        let pause = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        self.pause_flag = Some(pause.clone());
        self.cancel_flag = Some(cancel.clone());
        self.job_paused = false;
        self.job_running = true;
        self.job_done_items = 0;
        self.job_total_items = 1;
        self.job_progress = 0.0;
        self.job_label = format!(
            "SFTP downloading {} item(s) to {}...",
            paths_vec.len(),
            dest_dir.display()
        );
        self.unzip_active.clear();
        self.restic_active = Some(("SFTP SCAN".into(), 0.0, "Scanning remote files...".into()));
        self.upload_pending_after_job = false;

        let tx = self.tx.clone();
        let ctx_c = ctx.clone();
        rt.spawn(async move {
            let (ptx, mut prx) = mpsc::unbounded_channel();
            let fwd_tx = tx.clone();
            let fwd_ctx = ctx_c.clone();
            let fwd = tokio::spawn(async move {
                while let Some(ev) = prx.recv().await {
                    let _ = fwd_tx.send(ArchiveBgEvent::SftpDownloadProgress(ev));
                    fwd_ctx.request_repaint();
                }
            });
            let res =
                download_remote_entries(client, paths_vec, dest_dir.clone(), 4, pause, cancel, ptx)
                    .await;
            let _ = fwd.await;
            let _ = tx.send(ArchiveBgEvent::SftpDownloadFinished {
                dest_dir,
                result: res.map(|v| v.len()).map_err(|e| e.to_string()),
            });
            ctx_c.request_repaint();
        });
    }

    pub(super) fn spawn_sftp_download_and_archive(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        paths: &AppPaths,
        remote_paths: Vec<String>,
        mode: SftpArchiveMode,
        actions: &mut Vec<ArchiveAction>,
    ) {
        let Some(repo) = self.active_repo().cloned() else {
            actions.push(ArchiveAction::Toast(
                ToastTone::Warn,
                "Create or select an Archive repository first.".into(),
            ));
            return;
        };
        if !repo.has_local() {
            actions.push(ArchiveAction::Toast(
                ToastTone::Warn,
                "Configure a Local Repository path first (EDIT repo).".into(),
            ));
            return;
        }
        let Some(client) = self.sftp.client.clone() else {
            actions.push(ArchiveAction::Toast(
                ToastTone::Warn,
                "Connect to an SFTP server first.".into(),
            ));
            return;
        };

        let pause = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        self.pause_flag = Some(pause.clone());
        self.cancel_flag = Some(cancel.clone());
        self.job_paused = false;
        self.job_running = true;
        self.job_done_items = 0;
        self.job_total_items = 1;
        self.job_progress = 0.0;
        self.job_label = format!("SFTP download & archive -> {}", repo.name);
        self.unzip_active.clear();
        self.restic_active = Some(("SFTP SCAN".into(), 0.0, "Scanning remote files...".into()));
        self.upload_pending_after_job = repo.upload_after_archive && repo.has_remote();

        let existing_tags = self.existing_day_tags();
        let tools_dir = paths.tools_dir();
        let default_staging = paths.archive_staging_dir();
        let tx = self.tx.clone();
        let ctx_c = ctx.clone();

        rt.spawn(async move {
            let (ptx, mut prx) = mpsc::unbounded_channel();
            let fwd_tx = tx.clone();
            let fwd_ctx = ctx_c.clone();
            let fwd = tokio::spawn(async move {
                while let Some(ev) = prx.recv().await {
                    let _ = fwd_tx.send(ArchiveBgEvent::Progress(ev));
                    fwd_ctx.request_repaint();
                }
            });
            download_and_archive_from_sftp(
                client,
                remote_paths,
                mode,
                existing_tags,
                repo,
                tools_dir,
                default_staging,
                4,
                pause,
                cancel,
                ptx,
            )
            .await;
            let _ = fwd.await;
            ctx_c.request_repaint();
        });
    }

    pub(super) fn handle_sftp_progress(
        &mut self,
        ev: SftpProgressEvent,
        actions: &mut Vec<ArchiveAction>,
    ) {
        match ev {
            SftpProgressEvent::Scanning {
                files_found,
                bytes_found,
            } => {
                self.restic_active = Some((
                    "SFTP SCAN".into(),
                    0.0,
                    format!("{files_found} file(s), {}", format_bytes(bytes_found)),
                ));
            }
            SftpProgressEvent::TransferProgress {
                files_done,
                files_total,
                bytes_done,
                bytes_total,
                current_file,
                bytes_per_sec,
            } => {
                let pct = if bytes_total > 0 {
                    (bytes_done as f32 / bytes_total as f32).clamp(0.0, 1.0)
                } else if files_total > 0 {
                    (files_done as f32 / files_total as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                self.job_progress = pct;
                let mb_s = bytes_per_sec / (1024.0 * 1024.0);
                let cur = if current_file.is_empty() {
                    String::new()
                } else {
                    format!(" · {current_file}")
                };
                let detail = format!(
                    "{files_done}/{files_total} · {} / {} · {mb_s:.1} MB/s{cur}",
                    format_bytes(bytes_done),
                    format_bytes(bytes_total)
                );
                self.restic_active = Some(("SFTP DOWNLOAD".into(), pct, detail.clone()));
                actions.push(ArchiveAction::TaskProgress(Some((pct, detail))));
            }
            SftpProgressEvent::Log(msg) => {
                self.push_log(msg);
            }
            SftpProgressEvent::Completed { .. } | SftpProgressEvent::Error(_) => {}
        }
    }

    pub(super) fn ui_sftp_tab(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        palette: &Palette,
        rt: &Arc<tokio::runtime::Runtime>,
        paths: &AppPaths,
        actions: &mut Vec<ArchiveAction>,
    ) {
        // Sync selected server when active repo switches.
        if let Some(repo) = self.active_repo().cloned()
            && self.sftp.last_synced_repo_id.as_deref() != Some(&repo.id)
        {
            self.sftp.last_synced_repo_id = Some(repo.id.clone());
            if let Some(ref sid) = repo.default_sftp_server_id
                && self.sftp.server_store.get(sid).is_some()
                && self.sftp.client.is_none()
            {
                self.sftp.selected_server_id = Some(sid.clone());
            }
        }

        // 1. Server Connection Bar
        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                theme::section_header(ui, palette, "SFTP SERVER", palette.focus);
                ui.add_space(6.0);

                let is_connected = self.sftp.client.is_some();
                if let Some(ref cli) = self.sftp.client {
                    theme::term_badge(
                        ui,
                        &format!("CONNECTED {}@{}:{}", cli.username(), cli.host(), cli.port()),
                        palette.on_focus,
                        palette.mr,
                    );
                } else if self.sftp.connecting {
                    theme::term_badge(ui, "CONNECTING...", palette.on_focus, palette.warn);
                } else {
                    theme::term_badge(ui, "DISCONNECTED", palette.ink_muted, palette.bg);
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::term_button(ui, palette, "+ NEW SERVER", ButtonTone::Secondary)
                        .clicked()
                    {
                        self.sftp.open_new_server_modal();
                    }
                    if let Some(srv) = self.sftp.selected_server().cloned() {
                        if theme::term_button(ui, palette, "DELETE", ButtonTone::Danger)
                            .on_hover_text("Delete saved SFTP server profile")
                            .clicked()
                            && !is_connected
                        {
                            self.sftp.server_store.remove(&srv.id);
                            let _ = self.sftp.server_store.save(&paths.sftp_servers_file());
                            self.sftp.selected_server_id =
                                self.sftp.server_store.servers.first().map(|s| s.id.clone());
                        }
                        if theme::term_button(ui, palette, "EDIT", ButtonTone::Subtle).clicked() {
                            self.sftp.open_edit_server_modal(&srv);
                        }
                    }
                });
            });

            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("SERVER:")
                        .monospace()
                        .size(11.5)
                        .color(palette.ink_muted),
                );
                let selected_label = self
                    .sftp
                    .selected_server()
                    .map(|s| format!("{} ({}@{}:{})", s.name, s.username, s.host, s.port))
                    .unwrap_or_else(|| "<no servers saved>".into());

                let mut chosen_id = self.sftp.selected_server_id.clone().unwrap_or_default();
                egui::ComboBox::from_id_salt("sftp_server_select")
                    .selected_text(RichText::new(&selected_label).monospace().size(11.5))
                    .width(280.0)
                    .show_ui(ui, |ui| {
                        for srv in &self.sftp.server_store.servers {
                            let lbl =
                                format!("{} ({}@{}:{})", srv.name, srv.username, srv.host, srv.port);
                            ui.selectable_value(&mut chosen_id, srv.id.clone(), lbl);
                        }
                    });
                if !chosen_id.is_empty()
                    && self.sftp.selected_server_id.as_deref() != Some(&chosen_id)
                {
                    self.sftp.selected_server_id = Some(chosen_id);
                    self.sftp.session_password.clear();
                    self.sftp.session_passphrase.clear();
                }

                if let Some(srv) = self.sftp.selected_server().cloned() {
                    let is_connected = self.sftp.client.is_some();
                    if !is_connected {
                        match srv.auth_kind {
                            SftpAuthKind::Password if srv.saved_password.is_none() => {
                                ui.label(
                                    RichText::new("PASS:")
                                        .monospace()
                                        .size(11.0)
                                        .color(palette.ink_muted),
                                );
                                ui.add_sized(
                                    [140.0, 22.0],
                                    egui::TextEdit::singleline(&mut self.sftp.session_password)
                                        .password(true)
                                        .hint_text("server password"),
                                );
                            }
                            SftpAuthKind::KeyFile => {
                                ui.label(
                                    RichText::new("KEY PASS:")
                                        .monospace()
                                        .size(11.0)
                                        .color(palette.ink_muted),
                                );
                                ui.add_sized(
                                    [130.0, 22.0],
                                    egui::TextEdit::singleline(&mut self.sftp.session_passphrase)
                                        .password(true)
                                        .hint_text("optional passphrase"),
                                );
                            }
                            _ => {}
                        }
                    }

                    if is_connected {
                        if theme::term_button(ui, palette, "DISCONNECT", ButtonTone::Danger)
                            .clicked()
                            && let Some(cli) = self.sftp.client.take()
                        {
                            self.sftp.connected_server_id = None;
                            self.sftp.entries.clear();
                            self.sftp.selected_paths.clear();
                            let ctx_c = ctx.clone();
                            rt.spawn(async move {
                                let _ = cli.disconnect().await;
                                ctx_c.request_repaint();
                            });
                            self.push_log("SFTP: disconnected.");
                        }
                    } else if !self.sftp.connecting
                        && theme::term_button(ui, palette, "CONNECT", ButtonTone::Cta).clicked()
                    {
                        let linked_path = self.active_repo().and_then(|r| {
                            if r.default_sftp_server_id.as_deref() == Some(&srv.id) {
                                r.default_sftp_remote_path.clone()
                            } else {
                                None
                            }
                        });
                        let policy = HostKeyPolicy::CheckKnownHosts(
                            self.sftp.known_hosts.clone(),
                        );
                        self.spawn_sftp_connect(rt, ctx, srv.clone(), linked_path, policy);
                    }

                    if let Some(repo) = self.active_repo().cloned() {
                        let is_linked = repo.default_sftp_server_id.as_deref() == Some(&srv.id);
                        let link_lbl = if is_linked {
                            "UPDATE REPO LINK"
                        } else {
                            "LINK TO REPO"
                        };
                        if theme::term_button(ui, palette, link_lbl, ButtonTone::Subtle)
                            .on_hover_text(
                                "Save this SFTP server & current remote path as default for the active archive repository",
                            )
                            .clicked()
                        {
                            let path_to_save = if self.sftp.client.is_some() {
                                Some(self.sftp.current_path.clone())
                            } else {
                                Some(srv.default_remote_path.clone())
                            };
                            if let Some(r_mut) = self.active_repo_mut() {
                                r_mut.default_sftp_server_id = Some(srv.id.clone());
                                r_mut.default_sftp_remote_path = path_to_save;
                            }
                            let _ = self.store.save(&paths.archives_file());
                            actions.push(ArchiveAction::Toast(
                                ToastTone::Mr,
                                format!("Linked SFTP server '{}' to '{}'", srv.name, repo.name),
                            ));
                        }
                    }
                }
            });
        });

        ui.add_space(6.0);

        // 2. Remote File Browser + Action Footer
        if self.sftp.client.is_none() {
            theme::term_surface(ui, palette, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    ui.add_space(28.0);
                    let msg = if self.sftp.server_store.servers.is_empty() {
                        "No SFTP servers configured yet. Click + NEW SERVER to add your Minecraft host (e.g. port 22 or 2022 for Pterodactyl)."
                    } else if self.sftp.connecting {
                        "Connecting via SSH/SFTP..."
                    } else {
                        "Select a saved SFTP server above and click CONNECT to browse remote files."
                    };
                    ui.label(RichText::new(msg).monospace().size(12.0).color(palette.ink_muted));
                    ui.add_space(28.0);
                });
            });
            return;
        }

        // Connected: Path bar + File List + Action Footer
        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());

            // Breadcrumbs + Navigation bar
            ui.horizontal(|ui| {
                if theme::term_button(ui, palette, "UP", ButtonTone::Subtle)
                    .on_hover_text("Go to parent folder")
                    .clicked()
                    && !self.sftp.loading_dir
                {
                    let p = parent_remote_path(&self.sftp.current_path);
                    self.spawn_sftp_list_dir(rt, ctx, p);
                }
                if theme::term_button(ui, palette, "REFRESH", ButtonTone::Secondary).clicked()
                    && !self.sftp.loading_dir
                {
                    let p = self.sftp.current_path.clone();
                    self.spawn_sftp_list_dir(rt, ctx, p);
                }
                if let Some(srv) = self.sftp.selected_server().cloned()
                    && theme::term_button(ui, palette, "HOME", ButtonTone::Subtle)
                        .on_hover_text(format!("Go to {}", srv.default_remote_path))
                        .clicked()
                    && !self.sftp.loading_dir
                {
                    self.spawn_sftp_list_dir(rt, ctx, srv.default_remote_path);
                }

                let resp = ui.add_sized(
                    [(ui.available_width() - 74.0).max(160.0), 22.0],
                    egui::TextEdit::singleline(&mut self.sftp.path_input)
                        .font(egui::FontId::monospace(11.5)),
                );
                let go_clicked = theme::term_button(ui, palette, "GO", ButtonTone::Focus).clicked();
                let enter_pressed =
                    resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if (go_clicked || enter_pressed) && !self.sftp.loading_dir {
                    let target = self.sftp.path_input.trim().to_string();
                    if !target.is_empty() {
                        self.spawn_sftp_list_dir(rt, ctx, target);
                    }
                }
            });

            ui.add_space(4.0);
            // Filter + Selection controls
            ui.horizontal(|ui| {
                theme::term_search_bar(
                    ui,
                    palette,
                    &mut self.sftp.filter,
                    "/",
                    "filter remote files...",
                    240.0,
                );
                if theme::term_button(ui, palette, "ALL", ButtonTone::Subtle).clicked() {
                    let flt = self.sftp.filter.trim().to_ascii_lowercase();
                    for e in &self.sftp.entries {
                        if flt.is_empty() || e.name.to_ascii_lowercase().contains(&flt) {
                            self.sftp.selected_paths.insert(e.path.clone());
                        }
                    }
                }
                if theme::term_button(ui, palette, "CLEAR", ButtonTone::Subtle).clicked() {
                    self.sftp.selected_paths.clear();
                }
                ui.label(
                    RichText::new(format!(
                        "{} entries · {} selected",
                        self.sftp.entries.len(),
                        self.sftp.selected_paths.len()
                    ))
                    .monospace()
                    .size(11.0)
                    .color(palette.ink_muted),
                );
                if self.sftp.loading_dir {
                    theme::term_badge(ui, "LOADING...", palette.on_focus, palette.warn);
                }
            });

            ui.add_space(4.0);
            theme::term_divider(ui, palette);

            // Scrollable remote entries list
            let list_h = (ui.available_height() - 100.0).max(200.0);
            let flt = self.sftp.filter.trim().to_ascii_lowercase();
            let mut nav_target: Option<String> = None;

            egui::ScrollArea::vertical()
                .id_salt("sftp_file_browser_scroll")
                .max_height(list_h)
                .show(ui, |ui| {
                    for entry in &self.sftp.entries {
                        if !flt.is_empty() && !entry.name.to_ascii_lowercase().contains(&flt) {
                            continue;
                        }
                        let mut checked = self.sftp.selected_paths.contains(&entry.path);
                        ui.horizontal(|ui| {
                            if theme::term_toggle(ui, palette, &mut checked, "", palette.focus)
                                .changed()
                            {
                                if checked {
                                    self.sftp.selected_paths.insert(entry.path.clone());
                                } else {
                                    self.sftp.selected_paths.remove(&entry.path);
                                }
                            }
                            let (badge, col) = if entry.is_dir {
                                ("DIR", palette.focus)
                            } else if entry.is_symlink {
                                ("LNK", palette.player)
                            } else {
                                ("FILE", palette.ink_muted)
                            };
                            theme::term_badge_bordered(ui, badge, col, palette.bg, col);

                            let name_w = (ui.available_width() - 220.0).max(160.0);
                            let name_rt = RichText::new(&entry.name).monospace().size(12.0).color(
                                if entry.is_dir {
                                    palette.ink
                                } else {
                                    palette.ink_dim
                                },
                            );
                            let resp = ui
                                .add_sized([name_w, 20.0], egui::Button::new(name_rt).frame(false));
                            if entry.is_dir && resp.double_clicked() {
                                nav_target = Some(entry.path.clone());
                            } else if entry.is_dir && resp.clicked() {
                                // Single click toggles selection or double click enters; provide OPEN button too
                                if checked {
                                    self.sftp.selected_paths.remove(&entry.path);
                                } else {
                                    self.sftp.selected_paths.insert(entry.path.clone());
                                }
                            }
                            if entry.is_dir
                                && theme::term_button(ui, palette, "OPEN", ButtonTone::Subtle)
                                    .clicked()
                            {
                                nav_target = Some(entry.path.clone());
                            }

                            let size_str = if entry.is_dir {
                                "—".to_string()
                            } else {
                                format_bytes(entry.size)
                            };
                            ui.add_sized(
                                [80.0, 20.0],
                                egui::Label::new(
                                    RichText::new(size_str)
                                        .monospace()
                                        .size(11.0)
                                        .color(palette.ink_muted),
                                ),
                            );
                            ui.label(
                                RichText::new(format_unix_mtime(entry.modified))
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.ink_muted),
                            );
                        });
                    }
                });

            if let Some(dir) = nav_target
                && !self.sftp.loading_dir
            {
                self.spawn_sftp_list_dir(rt, ctx, dir);
            }

            ui.add_space(6.0);
            theme::term_divider(ui, palette);
            ui.add_space(4.0);

            // Action Footer
            let sel_count = self.sftp.selected_paths.len();
            let can_act = sel_count > 0 && !self.job_running;
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(
                        can_act && self.active_repo().is_some(),
                        egui::Button::new(
                            RichText::new(format!("DOWNLOAD & ARCHIVE ({sel_count})"))
                                .monospace()
                                .size(12.0)
                                .strong(),
                        ),
                    )
                    .clicked()
                {
                    let selected_entries: Vec<SftpEntry> = self
                        .sftp
                        .entries
                        .iter()
                        .filter(|e| self.sftp.selected_paths.contains(&e.path))
                        .cloned()
                        .collect();
                    let existing = self.existing_day_tags();
                    match detect_archive_mode(&selected_entries, &existing) {
                        SftpArchiveMode::SingleSnapshot { label } => {
                            self.sftp.archive_single_mode = true;
                            self.sftp.archive_label_input = label;
                        }
                        SftpArchiveMode::PerItemScan => {
                            self.sftp.archive_single_mode = false;
                            self.sftp.archive_label_input = suggest_next_snapshot_label(&existing);
                        }
                    }
                    let mut paths_vec: Vec<String> =
                        self.sftp.selected_paths.iter().cloned().collect();
                    paths_vec.sort();
                    self.sftp.archive_selected_paths = paths_vec;
                    self.sftp.show_archive_modal = true;
                }

                if ui
                    .add_enabled(
                        can_act,
                        egui::Button::new(
                            RichText::new("DOWNLOAD TO FOLDER...")
                                .monospace()
                                .size(12.0),
                        ),
                    )
                    .clicked()
                {
                    let default_dir = paths.root.display().to_string();
                    self.spawn_pick_folder(
                        rt,
                        ctx,
                        FolderPickTarget::SftpDownloadDest,
                        &default_dir,
                    );
                }

                ui.label(
                    RichText::new("Tip: double-click a folder or click OPEN to navigate.")
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
            });
        });
    }

    pub(super) fn ui_sftp_modals(
        &mut self,
        ctx: &egui::Context,
        palette: &Palette,
        rt: &Arc<tokio::runtime::Runtime>,
        paths: &AppPaths,
        actions: &mut Vec<ArchiveAction>,
    ) {
        if self.sftp.show_server_modal {
            self.ui_sftp_server_modal(ctx, palette, rt, paths, actions);
        }
        if self.sftp.host_key_prompt.is_some() {
            self.ui_sftp_host_key_modal(ctx, palette, rt, paths);
        }
        if self.sftp.show_archive_modal {
            self.ui_sftp_archive_modal(ctx, palette, rt, paths, actions);
        }
    }

    fn ui_sftp_server_modal(
        &mut self,
        ctx: &egui::Context,
        palette: &Palette,
        rt: &Arc<tokio::runtime::Runtime>,
        paths: &AppPaths,
        actions: &mut Vec<ArchiveAction>,
    ) {
        let title = if self.sftp.editing_server_id.is_some() {
            "EDIT SFTP SERVER"
        } else {
            "NEW SFTP SERVER"
        };
        egui::Window::new(title)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .default_width(470.0)
            .show(ctx, |ui| {
                ui.set_width(450.0);

                ui.label(
                    RichText::new("SERVER NAME")
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
                ui.add_sized(
                    [440.0, 24.0],
                    egui::TextEdit::singleline(&mut self.sftp.form_name)
                        .hint_text("e.g. SMP Survival Server"),
                );

                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("HOST")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        ui.add_sized(
                            [330.0, 24.0],
                            egui::TextEdit::singleline(&mut self.sftp.form_host)
                                .hint_text("sftp.example.com or 192.168.1.10"),
                        );
                    });
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("PORT")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        ui.add_sized(
                            [100.0, 24.0],
                            egui::TextEdit::singleline(&mut self.sftp.form_port)
                                .hint_text("22 / 2022"),
                        );
                    });
                });

                ui.label(
                    RichText::new("USERNAME")
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
                ui.add_sized(
                    [440.0, 24.0],
                    egui::TextEdit::singleline(&mut self.sftp.form_username),
                );

                ui.label(
                    RichText::new("DEFAULT REMOTE PATH")
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
                ui.add_sized(
                    [440.0, 24.0],
                    egui::TextEdit::singleline(&mut self.sftp.form_default_path)
                        .hint_text("/ or /home/container"),
                );

                ui.add_space(4.0);
                ui.label(
                    RichText::new("AUTHENTICATION")
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
                ui.horizontal(|ui| {
                    ui.radio_value(
                        &mut self.sftp.form_auth_kind,
                        SftpAuthKind::Password,
                        "Password",
                    );
                    ui.radio_value(
                        &mut self.sftp.form_auth_kind,
                        SftpAuthKind::KeyFile,
                        "SSH Private Key",
                    );
                });

                match self.sftp.form_auth_kind {
                    SftpAuthKind::Password => {
                        theme::term_toggle(
                            ui,
                            palette,
                            &mut self.sftp.form_remember_password,
                            "Remember password in sftp_servers.json",
                            palette.focus,
                        );
                        if self.sftp.form_remember_password {
                            ui.horizontal(|ui| {
                                ui.add_sized(
                                    [370.0, 24.0],
                                    egui::TextEdit::singleline(&mut self.sftp.form_password)
                                        .password(!self.sftp.form_show_password),
                                );
                                let lbl = if self.sftp.form_show_password {
                                    "HIDE"
                                } else {
                                    "SHOW"
                                };
                                if theme::term_button(ui, palette, lbl, ButtonTone::Subtle)
                                    .clicked()
                                {
                                    self.sftp.form_show_password = !self.sftp.form_show_password;
                                }
                            });
                        }
                    }
                    SftpAuthKind::KeyFile => {
                        ui.label(
                            RichText::new("PRIVATE KEY FILE")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        ui.horizontal(|ui| {
                            ui.add_sized(
                                [355.0, 24.0],
                                egui::TextEdit::singleline(&mut self.sftp.form_key_path)
                                    .hint_text("~/.ssh/id_ed25519"),
                            );
                            if theme::term_button(ui, palette, "BROWSE", ButtonTone::Secondary)
                                .clicked()
                            {
                                let tx = self.tx.clone();
                                let ctx_c = ctx.clone();
                                rt.spawn(async move {
                                    let picked = tokio::task::spawn_blocking(move || {
                                        let mut dlg = rfd::FileDialog::new()
                                            .set_title("Select SSH Private Key");
                                        if let Some(home) = std::env::var_os("USERPROFILE")
                                            .or_else(|| std::env::var_os("HOME"))
                                        {
                                            let ssh_dir = PathBuf::from(home).join(".ssh");
                                            if ssh_dir.is_dir() {
                                                dlg = dlg.set_directory(ssh_dir);
                                            }
                                        }
                                        dlg.pick_file()
                                    })
                                    .await
                                    .ok()
                                    .flatten();
                                    if let Some(p) = picked {
                                        let _ = tx.send(ArchiveBgEvent::SftpKeyFilePicked(p));
                                        ctx_c.request_repaint();
                                    }
                                });
                            }
                        });
                    }
                }

                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let port_ok = self
                        .sftp
                        .form_port
                        .trim()
                        .parse::<u16>()
                        .is_ok_and(|p| p > 0);
                    let valid = !self.sftp.form_host.trim().is_empty()
                        && !self.sftp.form_username.trim().is_empty()
                        && port_ok
                        && (self.sftp.form_auth_kind != SftpAuthKind::KeyFile
                            || !self.sftp.form_key_path.trim().is_empty());

                    if ui
                        .add_enabled(
                            valid,
                            egui::Button::new(RichText::new("SAVE SERVER").monospace().strong()),
                        )
                        .clicked()
                    {
                        let port = self.sftp.form_port.trim().parse::<u16>().unwrap_or(22);
                        let name = if self.sftp.form_name.trim().is_empty() {
                            self.sftp.form_host.trim().to_string()
                        } else {
                            self.sftp.form_name.trim().to_string()
                        };
                        let mut cfg = SftpServerConfig::new(
                            name,
                            self.sftp.form_host.trim(),
                            port,
                            self.sftp.form_username.trim(),
                            self.sftp.form_auth_kind,
                        );
                        if let Some(ref existing_id) = self.sftp.editing_server_id {
                            cfg.id = existing_id.clone();
                        }
                        cfg.remember_password = self.sftp.form_remember_password;
                        cfg.saved_password =
                            if cfg.remember_password && !self.sftp.form_password.is_empty() {
                                Some(self.sftp.form_password.clone())
                            } else {
                                None
                            };
                        cfg.key_path = if self.sftp.form_key_path.trim().is_empty() {
                            None
                        } else {
                            Some(PathBuf::from(self.sftp.form_key_path.trim()))
                        };
                        cfg.default_remote_path = if self.sftp.form_default_path.trim().is_empty() {
                            "/".to_string()
                        } else {
                            self.sftp.form_default_path.trim().to_string()
                        };
                        let id = cfg.id.clone();
                        let label = cfg.name.clone();
                        self.sftp.server_store.upsert(cfg);
                        let _ = self.sftp.server_store.save(&paths.sftp_servers_file());
                        self.sftp.selected_server_id = Some(id);
                        self.sftp.show_server_modal = false;
                        actions.push(ArchiveAction::Toast(
                            ToastTone::Mr,
                            format!("Saved SFTP server '{label}'"),
                        ));
                    }
                    if theme::term_button(ui, palette, "CANCEL", ButtonTone::Subtle).clicked() {
                        self.sftp.show_server_modal = false;
                    }
                });
            });
    }

    fn ui_sftp_host_key_modal(
        &mut self,
        ctx: &egui::Context,
        palette: &Palette,
        rt: &Arc<tokio::runtime::Runtime>,
        paths: &AppPaths,
    ) {
        let Some(prompt) = self.sftp.host_key_prompt.clone() else {
            return;
        };
        let is_mismatch = prompt.expected_fingerprint.is_some();
        let title = if is_mismatch {
            "WARNING: SSH HOST KEY CHANGED"
        } else {
            "VERIFY SSH HOST KEY"
        };

        egui::Window::new(title)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .default_width(480.0)
            .show(ctx, |ui| {
                ui.set_width(460.0);
                if let Some(ref expected) = prompt.expected_fingerprint {
                    ui.label(
                        RichText::new("The server's SSH host key does NOT match the previously trusted fingerprint! Only continue if the server was reinstalled or rotated its key.")
                            .monospace()
                            .size(11.5)
                            .color(palette.danger),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!("Expected: {expected}"))
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                } else {
                    ui.label(
                        RichText::new("First time connecting to this server. Confirm the host fingerprint below to trust it.")
                            .monospace()
                            .size(11.5)
                            .color(palette.ink_dim),
                    );
                }

                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!("Host: {}:{} ({})", prompt.host, prompt.port, prompt.algorithm))
                        .monospace()
                        .size(11.5)
                        .color(palette.ink),
                );
                ui.label(
                    RichText::new(format!("Fingerprint: {}", prompt.fingerprint))
                        .monospace()
                        .size(11.5)
                        .strong()
                        .color(if is_mismatch { palette.danger } else { palette.focus }),
                );

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    let trust_lbl = if is_mismatch {
                        "REPLACE & CONNECT"
                    } else {
                        "TRUST & CONNECT"
                    };
                    let tone = if is_mismatch {
                        ButtonTone::Danger
                    } else {
                        ButtonTone::Cta
                    };
                    if theme::term_button(ui, palette, trust_lbl, tone).clicked() {
                        self.sftp.known_hosts.trust_or_replace(KnownHostEntry {
                            host: prompt.host.clone(),
                            port: prompt.port,
                            algorithm: prompt.algorithm.clone(),
                            fingerprint: prompt.fingerprint.clone(),
                            first_seen_at: chrono::Utc::now(),
                        });
                        let _ = self.sftp.known_hosts.save(&paths.sftp_known_hosts_file());
                        self.sftp.host_key_prompt = None;
                        if let Some(srv) = self.sftp.selected_server().cloned() {
                            let linked_path = self.active_repo().and_then(|r| {
                                if r.default_sftp_server_id.as_deref() == Some(&srv.id) {
                                    r.default_sftp_remote_path.clone()
                                } else {
                                    None
                                }
                            });
                            self.spawn_sftp_connect(
                                rt,
                                ctx,
                                srv,
                                linked_path,
                                HostKeyPolicy::TrustFingerprint(prompt.fingerprint),
                            );
                        }
                    }
                    if theme::term_button(ui, palette, "CANCEL", ButtonTone::Subtle).clicked() {
                        self.sftp.host_key_prompt = None;
                    }
                });
            });
    }

    fn ui_sftp_archive_modal(
        &mut self,
        ctx: &egui::Context,
        palette: &Palette,
        rt: &Arc<tokio::runtime::Runtime>,
        paths: &AppPaths,
        actions: &mut Vec<ArchiveAction>,
    ) {
        let repo_name = self
            .active_repo()
            .map(|r| r.name.clone())
            .unwrap_or_else(|| "none".into());
        egui::Window::new("DOWNLOAD & ARCHIVE FROM SFTP")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .default_width(460.0)
            .show(ctx, |ui| {
                ui.set_width(440.0);
                ui.label(
                    RichText::new(format!(
                        "Selected {} remote path(s) -> Repository '{repo_name}'",
                        self.sftp.archive_selected_paths.len()
                    ))
                    .monospace()
                    .size(11.5)
                    .color(palette.ink_dim),
                );
                ui.add_space(6.0);

                ui.label(
                    RichText::new("ARCHIVE MODE")
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
                ui.radio_value(
                    &mut self.sftp.archive_single_mode,
                    true,
                    "Single Snapshot (e.g. world + world_nether + world_the_end)",
                );
                ui.radio_value(
                    &mut self.sftp.archive_single_mode,
                    false,
                    "Multiple Snapshots (auto-scan downloaded .zip / Day_* folders)",
                );

                if self.sftp.archive_single_mode {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("SNAPSHOT LABEL")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    ui.add_sized(
                        [430.0, 24.0],
                        egui::TextEdit::singleline(&mut self.sftp.archive_label_input)
                            .hint_text("e.g. Day_15 or 2026-12-14_19-30"),
                    );
                }

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    let valid = !self.sftp.archive_single_mode
                        || !self.sftp.archive_label_input.trim().is_empty();
                    if ui
                        .add_enabled(
                            valid,
                            egui::Button::new(
                                RichText::new("START DOWNLOAD & ARCHIVE")
                                    .monospace()
                                    .strong(),
                            ),
                        )
                        .clicked()
                    {
                        let mode = if self.sftp.archive_single_mode {
                            SftpArchiveMode::SingleSnapshot {
                                label: self.sftp.archive_label_input.trim().to_string(),
                            }
                        } else {
                            SftpArchiveMode::PerItemScan
                        };
                        let remote_paths = std::mem::take(&mut self.sftp.archive_selected_paths);
                        self.sftp.show_archive_modal = false;
                        self.spawn_sftp_download_and_archive(
                            rt,
                            ctx,
                            paths,
                            remote_paths,
                            mode,
                            actions,
                        );
                    }
                    if theme::term_button(ui, palette, "CANCEL", ButtonTone::Subtle).clicked() {
                        self.sftp.show_archive_modal = false;
                    }
                });
            });
    }
}
