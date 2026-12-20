mod backups;
mod console;
mod files;
mod modals;

use std::collections::VecDeque;
use std::path::Path;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Stroke};
use mub_core::{
    AppPaths, ConsoleEvent, PowerSignal, ProviderKind, PterodactylClient, RemoteBackup,
    RemoteFileEntry, RemoteServerSummary, ServerProvider, ServerProviderConfig,
    ServerProviderStore, ServerResources, ServerState, open_url_in_browser, open_url_in_webview,
};
use tokio::runtime::Runtime;
use tokio::sync::{mpsc, watch};

use crate::widgets::format::format_bytes;
use crate::widgets::theme::{self, ButtonTone, Palette};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerTab {
    Overview,
    Console,
    Files,
    Backups,
}

pub enum ServerBgEvent {
    ServersLoaded {
        provider_id: String,
        servers: Vec<RemoteServerSummary>,
    },
    ResourcesLoaded {
        server_id: String,
        resources: ServerResources,
    },
    ActionOk {
        message: String,
        refresh_resources: bool,
        refresh_files: bool,
        refresh_backups: bool,
    },
    ActionError {
        message: String,
    },
    FilesLoaded {
        dir: String,
        entries: Vec<RemoteFileEntry>,
    },
    FileRead {
        path: String,
        content: String,
    },
    BackupsLoaded {
        backups: Vec<RemoteBackup>,
    },
    OpenUrl(String),
    TestConnectionOk {
        count: usize,
    },
}

pub enum ConfirmKind {
    KillServer {
        provider_id: String,
        server_id: String,
        server_name: String,
    },
    DeleteFile {
        provider_id: String,
        server_id: String,
        root: String,
        name: String,
    },
    RestoreBackup {
        provider_id: String,
        server_id: String,
        backup_uuid: String,
        backup_name: String,
    },
    DeleteBackup {
        provider_id: String,
        server_id: String,
        backup_uuid: String,
        backup_name: String,
    },
    RemoveProvider {
        provider_id: String,
        provider_name: String,
    },
}

pub struct ServersView {
    pub store: ServerProviderStore,
    pub selected_provider_id: Option<String>,
    pub selected_server_id: Option<String>,
    pub active_tab: ServerTab,

    // Cached remote state
    pub servers: Vec<RemoteServerSummary>,
    pub resources: Option<ServerResources>,
    pub loading_servers: bool,
    pub last_status_message: Option<(bool, String)>,
    pub last_poll: Option<Instant>,

    // One-off session keys (used when remember_api_key is false)
    pub session_keys: std::collections::HashMap<String, String>,

    // Console
    pub console_lines: VecDeque<String>,
    pub console_filter: String,
    pub console_autoscroll: bool,
    pub console_input: String,
    pub console_history: Vec<String>,
    pub console_history_idx: Option<usize>,
    pub console_connected: bool,
    pub console_rx: Option<mpsc::UnboundedReceiver<ConsoleEvent>>,
    pub console_cancel: Option<watch::Sender<bool>>,

    // Files
    pub current_dir: String,
    pub files: Vec<RemoteFileEntry>,
    pub loading_files: bool,
    pub new_folder_name: String,
    pub show_new_folder: bool,
    pub editor_path: Option<String>,
    pub editor_content: String,
    pub editor_dirty: bool,

    // Backups
    pub backups: Vec<RemoteBackup>,
    pub loading_backups: bool,
    pub new_backup_name: String,
    pub new_backup_locked: bool,

    // Modals
    pub show_provider_modal: bool,
    pub editing_provider_id: Option<String>,
    pub modal_name: String,
    pub modal_kind: ProviderKind,
    pub modal_url: String,
    pub modal_api_key: String,
    pub modal_remember_key: bool,
    pub modal_notes: String,
    pub modal_testing: bool,
    pub modal_test_result: Option<(bool, String)>,
    pub confirm_modal: Option<ConfirmKind>,
    pub restore_truncate: bool,

    // Background event channel
    bg_tx: mpsc::UnboundedSender<ServerBgEvent>,
    bg_rx: mpsc::UnboundedReceiver<ServerBgEvent>,
}

impl ServersView {
    pub fn load(paths: &AppPaths) -> Self {
        let store = ServerProviderStore::load(&paths.server_providers_file()).unwrap_or_default();
        let selected_provider_id = store.providers.first().map(|p| p.id.clone());
        let (bg_tx, bg_rx) = mpsc::unbounded_channel();
        Self {
            store,
            selected_provider_id,
            selected_server_id: None,
            active_tab: ServerTab::Overview,
            servers: Vec::new(),
            resources: None,
            loading_servers: false,
            last_status_message: None,
            last_poll: None,
            session_keys: std::collections::HashMap::new(),
            console_lines: VecDeque::with_capacity(2000),
            console_filter: String::new(),
            console_autoscroll: true,
            console_input: String::new(),
            console_history: Vec::new(),
            console_history_idx: None,
            console_connected: false,
            console_rx: None,
            console_cancel: None,
            current_dir: "/".to_string(),
            files: Vec::new(),
            loading_files: false,
            new_folder_name: String::new(),
            show_new_folder: false,
            editor_path: None,
            editor_content: String::new(),
            editor_dirty: false,
            backups: Vec::new(),
            loading_backups: false,
            new_backup_name: String::new(),
            new_backup_locked: false,
            show_provider_modal: false,
            editing_provider_id: None,
            modal_name: String::new(),
            modal_kind: ProviderKind::Pterodactyl,
            modal_url: String::new(),
            modal_api_key: String::new(),
            modal_remember_key: true,
            modal_notes: String::new(),
            modal_testing: false,
            modal_test_result: None,
            confirm_modal: None,
            restore_truncate: false,
            bg_tx,
            bg_rx,
        }
    }

    pub fn disconnect_console(&mut self) {
        if let Some(cancel) = self.console_cancel.take() {
            let _ = cancel.send(true);
        }
        self.console_rx = None;
        self.console_connected = false;
    }

    pub fn selected_provider(&self) -> Option<&ServerProviderConfig> {
        let id = self.selected_provider_id.as_deref()?;
        self.store.get(id)
    }

    pub fn selected_server(&self) -> Option<&RemoteServerSummary> {
        let id = self.selected_server_id.as_deref()?;
        self.servers.iter().find(|s| s.identifier == id)
    }

    fn resolve_client(&self, provider_id: &str) -> Result<PterodactylClient, String> {
        let cfg = self
            .store
            .get(provider_id)
            .ok_or_else(|| "Provider not found".to_string())?;
        if !cfg.kind.supports_api() {
            return Err("This provider is a browser bookmark (no API access).".to_string());
        }
        let session = self.session_keys.get(provider_id).map(String::as_str);
        let key = cfg.resolve_api_key(session).ok_or_else(|| {
            "No API key available. Edit this provider to add a Pterodactyl ptlc_... key."
                .to_string()
        })?;
        PterodactylClient::new(&cfg.panel_url, key).map_err(|e| e.to_string())
    }

    pub fn refresh_servers(&mut self, rt: &Runtime, provider_id: String) {
        let client = match self.resolve_client(&provider_id) {
            Ok(c) => c,
            Err(e) => {
                self.last_status_message = Some((false, e));
                return;
            }
        };
        self.loading_servers = true;
        self.last_status_message = None;
        let tx = self.bg_tx.clone();
        rt.spawn(async move {
            match client.list_servers().await {
                Ok(servers) => {
                    let _ = tx.send(ServerBgEvent::ServersLoaded {
                        provider_id,
                        servers,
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

    pub fn refresh_resources(&mut self, rt: &Runtime) {
        let (Some(pid), Some(sid)) = (
            self.selected_provider_id.clone(),
            self.selected_server_id.clone(),
        ) else {
            return;
        };
        let Ok(client) = self.resolve_client(&pid) else {
            return;
        };
        self.last_poll = Some(Instant::now());
        let tx = self.bg_tx.clone();
        rt.spawn(async move {
            match client.get_resources(&sid).await {
                Ok(resources) => {
                    let _ = tx.send(ServerBgEvent::ResourcesLoaded {
                        server_id: sid,
                        resources,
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

    pub fn send_power(
        &mut self,
        rt: &Runtime,
        provider_id: String,
        server_id: String,
        signal: PowerSignal,
    ) {
        let client = match self.resolve_client(&provider_id) {
            Ok(c) => c,
            Err(e) => {
                self.last_status_message = Some((false, e));
                return;
            }
        };
        let tx = self.bg_tx.clone();
        rt.spawn(async move {
            match client.send_power(&server_id, signal).await {
                Ok(()) => {
                    let _ = tx.send(ServerBgEvent::ActionOk {
                        message: format!("Sent '{}' signal.", signal.as_str()),
                        refresh_resources: true,
                        refresh_files: false,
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

    pub fn drain_events(&mut self, rt: &Runtime, ctx: &egui::Context, is_active: bool) {
        while let Ok(ev) = self.bg_rx.try_recv() {
            match ev {
                ServerBgEvent::ServersLoaded {
                    provider_id,
                    servers,
                } => {
                    if self.selected_provider_id.as_deref() == Some(provider_id.as_str()) {
                        self.loading_servers = false;
                        self.servers = servers;
                        let keep = self
                            .selected_server_id
                            .as_deref()
                            .is_some_and(|sid| self.servers.iter().any(|s| s.identifier == sid));
                        if !keep {
                            self.selected_server_id =
                                self.servers.first().map(|s| s.identifier.clone());
                            self.resources = None;
                            self.files.clear();
                            self.backups.clear();
                            self.current_dir = "/".to_string();
                            self.disconnect_console();
                        }
                        self.refresh_resources(rt);
                    }
                }
                ServerBgEvent::ResourcesLoaded {
                    server_id,
                    resources,
                } => {
                    if self.selected_server_id.as_deref() == Some(server_id.as_str()) {
                        self.resources = Some(resources);
                    }
                }
                ServerBgEvent::ActionOk {
                    message,
                    refresh_resources,
                    refresh_files,
                    refresh_backups,
                } => {
                    self.last_status_message = Some((true, message));
                    if refresh_resources {
                        self.refresh_resources(rt);
                    }
                    if refresh_files {
                        self.refresh_files(rt);
                    }
                    if refresh_backups {
                        self.refresh_backups(rt);
                    }
                }
                ServerBgEvent::ActionError { message } => {
                    self.loading_servers = false;
                    self.loading_files = false;
                    self.loading_backups = false;
                    self.modal_testing = false;
                    self.modal_test_result = Some((false, message.clone()));
                    self.last_status_message = Some((false, message));
                }
                ServerBgEvent::FilesLoaded { dir, entries } => {
                    self.loading_files = false;
                    self.current_dir = dir;
                    self.files = entries;
                }
                ServerBgEvent::FileRead { path, content } => {
                    self.editor_path = Some(path);
                    self.editor_content = content;
                    self.editor_dirty = false;
                }
                ServerBgEvent::BackupsLoaded { backups } => {
                    self.loading_backups = false;
                    self.backups = backups;
                }
                ServerBgEvent::OpenUrl(url) => {
                    if let Err(e) = open_url_in_browser(&url) {
                        self.last_status_message =
                            Some((false, format!("Open browser failed: {e}")));
                    }
                }
                ServerBgEvent::TestConnectionOk { count } => {
                    self.modal_testing = false;
                    self.modal_test_result =
                        Some((true, format!("Connected! Found {count} server(s).")));
                }
            }
            ctx.request_repaint();
        }

        // Drain live console WebSocket events
        let mut pending_console = Vec::new();
        let mut disconnected = false;
        if let Some(rx) = &mut self.console_rx {
            while let Ok(ev) = rx.try_recv() {
                if matches!(ev, ConsoleEvent::Disconnected) {
                    disconnected = true;
                }
                pending_console.push(ev);
            }
        }
        for ev in pending_console {
            match ev {
                ConsoleEvent::Connected => {
                    self.console_connected = true;
                    self.push_console_line("[mub] Connected to live console.");
                }
                ConsoleEvent::Output(line) => {
                    self.push_console_line(&line);
                }
                ConsoleEvent::Status(state) => {
                    if let Some(r) = &mut self.resources {
                        r.state = state;
                    }
                }
                ConsoleEvent::Stats(stats) => {
                    self.resources = Some(stats);
                }
                ConsoleEvent::Error(err) => {
                    self.push_console_line(&format!("[mub error] {err}"));
                }
                ConsoleEvent::Disconnected => {
                    self.push_console_line("[mub] Disconnected from console.");
                }
            }
            ctx.request_repaint();
        }
        if disconnected {
            self.console_connected = false;
            self.console_rx = None;
            self.console_cancel = None;
        }

        // Rate-limited 5s polling ONLY while viewing SERVERS tab
        if is_active {
            if let Some(p) = self.selected_provider()
                && p.kind.supports_api()
                && self.selected_server_id.is_some()
                && !self.console_connected
            {
                let due = self
                    .last_poll
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(5));
                if due {
                    self.refresh_resources(rt);
                }
            }
            ctx.request_repaint_after(Duration::from_millis(500));
        } else if self.console_connected {
            self.disconnect_console();
        }
    }

    fn push_console_line(&mut self, line: &str) {
        if self.console_lines.len() >= 2000 {
            self.console_lines.pop_front();
        }
        self.console_lines.push_back(line.to_string());
    }

    pub fn save_store(&mut self, store_path: &Path) {
        if let Err(e) = self.store.save(store_path) {
            self.last_status_message = Some((false, format!("Failed to save providers: {e}")));
        }
    }

    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        rt: &Runtime,
        paths: &AppPaths,
        palette: &Palette,
    ) {
        let store_path = paths.server_providers_file();

        // Top action bar
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("SERVER PROVIDERS")
                    .monospace()
                    .strong()
                    .size(15.0)
                    .color(palette.ink),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::term_button(ui, palette, "[+] ADD PROVIDER", ButtonTone::Cta).clicked() {
                    self.open_add_provider_modal();
                }
                if let Some(pid) = self.selected_provider_id.clone()
                    && self
                        .selected_provider()
                        .is_some_and(|p| p.kind.supports_api())
                    && theme::term_button(ui, palette, "REFRESH", ButtonTone::Secondary).clicked()
                {
                    self.refresh_servers(rt, pid);
                }
            });
        });

        if let Some((ok, msg)) = &self.last_status_message {
            let color = if *ok { palette.bot } else { palette.danger };
            ui.label(RichText::new(msg).monospace().size(11.0).color(color));
        }

        ui.add_space(6.0);

        let panel_h = ui.available_height().max(240.0);
        ui.horizontal_top(|ui| {
            // Left column: providers + servers list (fixed width, scrollable)
            ui.allocate_ui_with_layout(
                egui::vec2(276.0, panel_h),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    ui.set_width(276.0);
                    egui::Frame::new()
                        .fill(palette.panel)
                        .stroke(Stroke::new(1.0_f32, palette.border))
                        .corner_radius(CornerRadius::same(2))
                        .inner_margin(Margin::same(8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            egui::ScrollArea::vertical()
                                .id_salt("servers_left_scroll")
                                .max_height((panel_h - 16.0).max(160.0))
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new("SAVED HOSTS")
                                            .monospace()
                                            .size(11.0)
                                            .color(palette.meta),
                                    );
                                    ui.add_space(4.0);
                                    if self.store.providers.is_empty() {
                                        ui.label(
                                            RichText::new("No providers added yet.\nClick [+] ADD PROVIDER to connect WiseHosting or any Pterodactyl host.")
                                                .monospace()
                                                .size(11.0)
                                                .color(palette.ink_dim),
                                        );
                                    }
                                    let providers = self.store.providers.clone();
                                    for p in providers {
                                        let selected = self.selected_provider_id.as_deref() == Some(p.id.as_str());
                                        let fill = if selected { palette.raised } else { palette.surface };
                                        let stroke = if selected { palette.focus } else { palette.border };
                                        egui::Frame::new()
                                            .fill(fill)
                                            .stroke(Stroke::new(1.0_f32, stroke))
                                            .inner_margin(Margin::same(6))
                                            .show(ui, |ui| {
                                                ui.set_width(ui.available_width());
                                                ui.horizontal(|ui| {
                                                    if ui
                                                        .selectable_label(
                                                            selected,
                                                            RichText::new(&p.name)
                                                                .monospace()
                                                                .strong()
                                                                .color(palette.ink),
                                                        )
                                                        .clicked()
                                                    {
                                                        self.selected_provider_id = Some(p.id.clone());
                                                        self.selected_server_id = None;
                                                        self.servers.clear();
                                                        self.resources = None;
                                                        self.disconnect_console();
                                                        if p.kind.supports_api() {
                                                            self.refresh_servers(rt, p.id.clone());
                                                        }
                                                    }
                                                });
                                                ui.label(
                                                    RichText::new(p.kind.label())
                                                        .monospace()
                                                        .size(10.0)
                                                        .color(palette.meta),
                                                );
                                                ui.horizontal_wrapped(|ui| {
                                                    if theme::term_button(ui, palette, "WIN", ButtonTone::Subtle)
                                                        .on_hover_text("Open panel in desktop window")
                                                        .clicked()
                                                    {
                                                        let _ = open_url_in_webview(
                                                            &p.browser_url(None),
                                                            &format!("{} — Panel", p.name),
                                                            &paths.webview_data_dir(),
                                                        );
                                                    }
                                                    if theme::term_button(ui, palette, "WEB", ButtonTone::Subtle)
                                                        .on_hover_text("Open panel in browser")
                                                        .clicked()
                                                    {
                                                        let _ = open_url_in_browser(&p.browser_url(None));
                                                    }
                                                    if theme::term_button(ui, palette, "EDIT", ButtonTone::Subtle).clicked() {
                                                        self.open_edit_provider_modal(&p);
                                                    }
                                                    if theme::term_button(ui, palette, "DEL", ButtonTone::Danger).clicked() {
                                                        self.confirm_modal = Some(ConfirmKind::RemoveProvider {
                                                            provider_id: p.id.clone(),
                                                            provider_name: p.name.clone(),
                                                        });
                                                    }
                                                });
                                            });
                                        ui.add_space(4.0);
                                    }

                                    if !self.servers.is_empty() {
                                        ui.separator();
                                        ui.label(
                                            RichText::new("SERVERS")
                                                .monospace()
                                                .size(11.0)
                                                .color(palette.meta),
                                        );
                                        ui.add_space(4.0);
                                        let servers = self.servers.clone();
                                        for s in servers {
                                            let is_sel =
                                                self.selected_server_id.as_deref() == Some(s.identifier.as_str());
                                            if ui
                                                .selectable_label(
                                                    is_sel,
                                                    RichText::new(format!("{} ({})", s.name, s.identifier))
                                                        .monospace()
                                                        .size(11.0),
                                                )
                                                .clicked()
                                            {
                                                self.selected_server_id = Some(s.identifier.clone());
                                                self.resources = None;
                                                self.files.clear();
                                                self.backups.clear();
                                                self.current_dir = "/".to_string();
                                                self.disconnect_console();
                                                self.refresh_resources(rt);
                                                if self.active_tab == ServerTab::Files {
                                                    self.refresh_files(rt);
                                                } else if self.active_tab == ServerTab::Backups {
                                                    self.refresh_backups(rt);
                                                }
                                            }
                                        }
                                    } else if self.loading_servers {
                                        ui.label(RichText::new("Loading servers...").monospace().size(11.0).color(palette.meta));
                                    }
                                });
                        });
                },
            );

            ui.add_space(8.0);

            // Right column: active provider/server workspace
            let right_w = ui.available_width().max(240.0);
            ui.allocate_ui_with_layout(
                egui::vec2(right_w, panel_h),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    ui.set_width(right_w);
                    egui::Frame::new()
                        .fill(palette.panel)
                        .stroke(Stroke::new(1.0_f32, palette.border))
                        .corner_radius(CornerRadius::same(2))
                        .inner_margin(Margin::same(10))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                    let Some(provider) = self.selected_provider().cloned() else {
                        ui.label(
                            RichText::new("Select or add a server provider on the left.")
                                .monospace()
                                .color(palette.ink_dim),
                        );
                        return;
                    };

                    if !provider.kind.supports_api() {
                        ui.label(
                            RichText::new(&provider.name)
                                .monospace()
                                .strong()
                                .size(14.0)
                                .color(palette.ink),
                        );
                        ui.label(
                            RichText::new(&provider.panel_url)
                                .monospace()
                                .color(palette.meta),
                        );
                        if let Some(notes) = &provider.notes {
                            ui.add_space(6.0);
                            ui.label(RichText::new(notes).monospace().color(palette.ink));
                        }
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            if theme::term_button(ui, palette, "OPEN IN WINDOW", ButtonTone::Cta)
                                .clicked()
                            {
                                let _ = open_url_in_webview(
                                    &provider.browser_url(None),
                                    &format!("{} — Panel", provider.name),
                                    &paths.webview_data_dir(),
                                );
                            }
                            if theme::term_button(
                                ui,
                                palette,
                                "OPEN IN BROWSER",
                                ButtonTone::Secondary,
                            )
                            .clicked()
                            {
                                let _ = open_url_in_browser(&provider.browser_url(None));
                            }
                        });
                        return;
                    }

                    let Some(server) = self.selected_server().cloned() else {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(&provider.name)
                                    .monospace()
                                    .strong()
                                    .color(palette.ink),
                            );
                            if theme::term_button(ui, palette, "LOAD SERVERS", ButtonTone::Cta)
                                .clicked()
                            {
                                self.refresh_servers(rt, provider.id.clone());
                            }
                            if theme::term_button(ui, palette, "OPEN PANEL", ButtonTone::Secondary)
                                .clicked()
                            {
                                let _ = open_url_in_browser(&provider.browser_url(None));
                            }
                        });
                        return;
                    };

                    // Server header + power controls
                    let state = self.resources.as_ref().map_or(ServerState::Unknown, |r| r.state);
                    let state_col = match state {
                        ServerState::Running => palette.bot,
                        ServerState::Starting | ServerState::Stopping => palette.warn,
                        ServerState::Offline => palette.danger,
                        ServerState::Unknown => palette.meta,
                    };
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(&server.name)
                                .monospace()
                                .strong()
                                .size(14.0)
                                .color(palette.ink),
                        );
                        ui.label(
                            RichText::new(format!("[{}]", state.label()))
                                .monospace()
                                .strong()
                                .color(state_col),
                        );
                        if let Some(addr) = &server.address {
                            ui.label(RichText::new(addr).monospace().color(palette.meta));
                            if theme::term_button(ui, palette, "COPY IP", ButtonTone::Subtle)
                                .clicked()
                            {
                                ctx.copy_text(addr.clone());
                            }
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if theme::term_button(ui, palette, "OPEN PANEL", ButtonTone::Secondary)
                                .clicked()
                            {
                                let _ = open_url_in_browser(
                                    &provider.browser_url(Some(&server.identifier)),
                                );
                            }
                            if theme::term_button(ui, palette, "OPEN IN WINDOW", ButtonTone::Cta)
                                .clicked()
                            {
                                let _ = open_url_in_webview(
                                    &provider.browser_url(Some(&server.identifier)),
                                    &format!("{} — {}", provider.name, server.name),
                                    &paths.webview_data_dir(),
                                );
                            }
                        });
                    });

                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if theme::term_button(ui, palette, "START", ButtonTone::Cta).clicked() {
                            self.send_power(
                                rt,
                                provider.id.clone(),
                                server.identifier.clone(),
                                PowerSignal::Start,
                            );
                        }
                        if theme::term_button(ui, palette, "RESTART", ButtonTone::Secondary).clicked() {
                            self.send_power(
                                rt,
                                provider.id.clone(),
                                server.identifier.clone(),
                                PowerSignal::Restart,
                            );
                        }
                        if theme::term_button(ui, palette, "STOP", ButtonTone::Secondary).clicked() {
                            self.send_power(
                                rt,
                                provider.id.clone(),
                                server.identifier.clone(),
                                PowerSignal::Stop,
                            );
                        }
                        if theme::term_button(ui, palette, "KILL", ButtonTone::Danger).clicked() {
                            self.confirm_modal = Some(ConfirmKind::KillServer {
                                provider_id: provider.id.clone(),
                                server_id: server.identifier.clone(),
                                server_name: server.name.clone(),
                            });
                        }
                    });

                    ui.add_space(8.0);
                    // Tabs
                    ui.horizontal(|ui| {
                        for (tab, label) in [
                            (ServerTab::Overview, "OVERVIEW"),
                            (ServerTab::Console, "CONSOLE"),
                            (ServerTab::Files, "FILES"),
                            (ServerTab::Backups, "BACKUPS"),
                        ] {
                            let active = self.active_tab == tab;
                            if ui
                                .selectable_label(
                                    active,
                                    RichText::new(label).monospace().strong().color(if active {
                                        palette.focus
                                    } else {
                                        palette.meta
                                    }),
                                )
                                .clicked()
                            {
                                self.active_tab = tab;
                                if tab == ServerTab::Files && self.files.is_empty() {
                                    self.refresh_files(rt);
                                } else if tab == ServerTab::Backups && self.backups.is_empty() {
                                    self.refresh_backups(rt);
                                }
                            }
                        }
                    });
                    ui.separator();

                    match self.active_tab {
                        ServerTab::Overview => {
                            self.ui_overview(ui, palette, &server);
                        }
                        ServerTab::Console => {
                            self.ui_console(ui, rt, palette, &provider.id, &server.identifier);
                        }
                        ServerTab::Files => {
                            self.ui_files(ui, rt, palette, &provider.id, &server.identifier);
                        }
                        ServerTab::Backups => {
                            self.ui_backups(ui, rt, palette, &provider.id, &server.identifier);
                        }
                    }
                        });
                },
            );
        });

        self.render_provider_modal(ctx, rt, palette, &store_path);
        self.render_confirm_modal(ctx, rt, palette, &store_path);
        self.render_file_editor_modal(ctx, rt, palette);
    }

    fn ui_overview(&self, ui: &mut egui::Ui, palette: &Palette, server: &RemoteServerSummary) {
        if !server.description.is_empty() {
            ui.label(
                RichText::new(&server.description)
                    .monospace()
                    .color(palette.meta),
            );
            ui.add_space(6.0);
        }
        let Some(r) = &self.resources else {
            ui.label(
                RichText::new("Fetching server resources...")
                    .monospace()
                    .color(palette.ink_dim),
            );
            return;
        };
        ui.horizontal_wrapped(|ui| {
            metric_card(
                ui,
                palette,
                "CPU",
                &format!("{:.1}% / {}%", r.cpu_absolute, server.limits.cpu_percent),
            );
            metric_card(
                ui,
                palette,
                "MEMORY",
                &format!(
                    "{} / {} MB",
                    format_bytes(r.memory_bytes),
                    server.limits.memory_mb
                ),
            );
            metric_card(
                ui,
                palette,
                "DISK",
                &format!(
                    "{} / {} MB",
                    format_bytes(r.disk_bytes),
                    server.limits.disk_mb
                ),
            );
            metric_card(ui, palette, "UPTIME", &format!("{}s", r.uptime_ms / 1000));
            metric_card(ui, palette, "NET RX", &format_bytes(r.network_rx_bytes));
            metric_card(ui, palette, "NET TX", &format_bytes(r.network_tx_bytes));
        });
    }
}

fn metric_card(ui: &mut egui::Ui, palette: &Palette, label: &str, value: &str) {
    egui::Frame::new()
        .fill(palette.surface)
        .stroke(Stroke::new(1.0_f32, palette.border))
        .inner_margin(Margin::same(8))
        .show(ui, |ui| {
            ui.set_min_width(140.0);
            ui.label(
                RichText::new(label)
                    .monospace()
                    .size(10.0)
                    .color(palette.meta),
            );
            ui.label(
                RichText::new(value)
                    .monospace()
                    .strong()
                    .size(12.0)
                    .color(palette.ink),
            );
        });
}

#[allow(dead_code)]
fn _unused_color_helper(_c: Color32) {}
