use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use chrono::{Local, TimeZone};
use eframe::egui::{
    self, Color32, CornerRadius, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Vec2,
};
use mub_core::{
    AppPaths, HostKeyPolicy, KnownHostEntry, MubError, SftpArchiveMode, SftpAuthKind, SftpClient,
    SftpCredentials, SftpEntry, SftpKnownHostsStore, SftpProgressEvent, SftpServerConfig,
    SftpServerStore, detect_archive_mode, download_and_archive_from_sftp, download_remote_entries,
    join_remote_path, normalize_sftp_host_and_port, parent_remote_path,
    suggest_next_snapshot_label,
};
use tokio::sync::mpsc;

use super::{ArchiveAction, ArchiveBgEvent, ArchiveViewState, FolderPickTarget};
use crate::app::ToastTone;
use crate::widgets::format::format_bytes;
use crate::widgets::theme::{self, ButtonTone, Palette};

const TREE_ROW_H: f32 = 24.0;
const TABLE_ROW_H: f32 = 26.0;
const TREE_PANE_W: f32 = 235.0;

#[derive(Debug, Clone)]
pub struct HostKeyPromptState {
    pub host: String,
    pub port: u16,
    pub algorithm: String,
    pub fingerprint: String,
    pub expected_fingerprint: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SftpSortCol {
    Name,
    Kind,
    Size,
    Modified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KindTone {
    Dir,
    Link,
    Archive,
    World,
    Config,
    Log,
    Plain,
}

impl KindTone {
    fn color(self, p: &Palette) -> Color32 {
        match self {
            Self::Dir => p.focus,
            Self::Link => p.player,
            Self::Archive => p.warn,
            Self::World => p.mr,
            Self::Config => p.meta,
            Self::Log => p.bot,
            Self::Plain => p.ink_muted,
        }
    }
}

#[derive(Debug, Clone)]
struct SftpDisplayRow {
    path: String,
    name: String,
    is_dir: bool,
    size: u64,
    size_label: String,
    modified: Option<i64>,
    mtime_label: String,
    kind_badge: &'static str,
    kind_tone: KindTone,
}

struct TreeNodeRow {
    path: String,
    name: String,
    depth: usize,
    expanded: bool,
    loading: bool,
    has_known_children: Option<bool>,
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

    // Explorer tree, breadcrumbs, history, sorting & virtualized rows
    pub dir_cache: HashMap<String, Vec<SftpEntry>>,
    pub expanded_dirs: HashSet<String>,
    pub loading_tree_dirs: HashSet<String>,
    pub show_tree_pane: bool,
    pub nav_back: Vec<String>,
    pub nav_forward: Vec<String>,
    pub editing_path: bool,
    pub show_hidden: bool,
    pub sort_col: SftpSortCol,
    pub sort_asc: bool,
    display_rows: Vec<SftpDisplayRow>,
    cached_filter_key: String,
    cached_show_hidden: bool,
    cached_sort: (SftpSortCol, bool),
    rows_dirty: bool,
    last_clicked_row: Option<usize>,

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
        let mut expanded_dirs = HashSet::new();
        expanded_dirs.insert("/".to_string());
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
            dir_cache: HashMap::new(),
            expanded_dirs,
            loading_tree_dirs: HashSet::new(),
            show_tree_pane: true,
            nav_back: Vec::new(),
            nav_forward: Vec::new(),
            editing_path: false,
            show_hidden: true,
            sort_col: SftpSortCol::Name,
            sort_asc: true,
            display_rows: Vec::new(),
            cached_filter_key: String::new(),
            cached_show_hidden: true,
            cached_sort: (SftpSortCol::Name, true),
            rows_dirty: true,
            last_clicked_row: None,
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

    pub fn reset_connection_state(&mut self) {
        self.connected_server_id = None;
        self.entries.clear();
        self.selected_paths.clear();
        self.dir_cache.clear();
        self.expanded_dirs.clear();
        self.expanded_dirs.insert("/".to_string());
        self.loading_tree_dirs.clear();
        self.nav_back.clear();
        self.nav_forward.clear();
        self.editing_path = false;
        self.display_rows.clear();
        self.last_clicked_row = None;
        self.rows_dirty = true;
    }

    pub fn on_connected(
        &mut self,
        server_id: String,
        client: Arc<SftpClient>,
        path: String,
        entries: Option<Vec<SftpEntry>>,
    ) {
        self.reset_connection_state();
        self.connected_server_id = Some(server_id);
        self.client = Some(client);
        let norm = normalize_remote_path(&path);
        self.current_path = norm.clone();
        self.path_input = norm.clone();
        self.expand_ancestors(&norm);
        if let Some(list) = entries {
            self.dir_cache.insert(norm, list.clone());
            self.entries = list;
        }
        self.rows_dirty = true;
    }

    pub fn on_dir_loaded(&mut self, path: String, list: Vec<SftpEntry>) {
        let norm = normalize_remote_path(&path);
        self.current_path = norm.clone();
        self.path_input = norm.clone();
        self.editing_path = false;
        self.expand_ancestors(&norm);
        self.dir_cache.insert(norm, list.clone());
        self.entries = list;
        self.selected_paths.clear();
        self.last_clicked_row = None;
        self.rows_dirty = true;
    }

    pub fn on_tree_dir_loaded(&mut self, path: String, result: Result<Vec<SftpEntry>, String>) {
        let norm = normalize_remote_path(&path);
        self.loading_tree_dirs.remove(&norm);
        if let Ok(list) = result {
            self.dir_cache.insert(norm, list);
        }
    }

    fn expand_ancestors(&mut self, path: &str) {
        let norm = normalize_remote_path(path);
        self.expanded_dirs.insert("/".to_string());
        let mut cur = String::new();
        for seg in norm.split('/').filter(|s| !s.is_empty()) {
            cur.push('/');
            cur.push_str(seg);
            self.expanded_dirs.insert(cur.clone());
        }
    }

    fn ensure_display_rows(&mut self) {
        let filter_key = self.filter.trim().to_ascii_lowercase();
        let sort_key = (self.sort_col, self.sort_asc);
        if !self.rows_dirty
            && self.cached_filter_key == filter_key
            && self.cached_show_hidden == self.show_hidden
            && self.cached_sort == sort_key
        {
            return;
        }

        self.cached_filter_key = filter_key.clone();
        self.cached_show_hidden = self.show_hidden;
        self.cached_sort = sort_key;
        self.rows_dirty = false;

        let mut rows: Vec<SftpDisplayRow> = self
            .entries
            .iter()
            .filter(|e| {
                if !self.show_hidden && e.name.starts_with('.') {
                    return false;
                }
                filter_key.is_empty() || e.name.to_ascii_lowercase().contains(&filter_key)
            })
            .map(|e| {
                let (kind_badge, kind_tone) = classify_entry(e);
                let size_label = if e.is_dir {
                    "—".to_string()
                } else {
                    format_bytes(e.size)
                };
                let mtime_label = format_unix_mtime(e.modified);
                SftpDisplayRow {
                    path: e.path.clone(),
                    name: e.name.clone(),
                    is_dir: e.is_dir,
                    size: e.size,
                    size_label,
                    modified: e.modified,
                    mtime_label,
                    kind_badge,
                    kind_tone,
                }
            })
            .collect();

        let asc = self.sort_asc;
        rows.sort_by(|a, b| {
            // Keep directories grouped before files unless explicitly sorting by size.
            let dir_cmp = if self.sort_col == SftpSortCol::Size {
                std::cmp::Ordering::Equal
            } else {
                b.is_dir.cmp(&a.is_dir)
            };
            if dir_cmp != std::cmp::Ordering::Equal {
                return dir_cmp;
            }
            let ord = match self.sort_col {
                SftpSortCol::Name => a
                    .name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
                    .then_with(|| a.name.cmp(&b.name)),
                SftpSortCol::Kind => a.kind_badge.cmp(b.kind_badge).then_with(|| {
                    a.name
                        .to_ascii_lowercase()
                        .cmp(&b.name.to_ascii_lowercase())
                }),
                SftpSortCol::Size => a
                    .is_dir
                    .cmp(&b.is_dir)
                    .then_with(|| a.size.cmp(&b.size))
                    .then_with(|| {
                        a.name
                            .to_ascii_lowercase()
                            .cmp(&b.name.to_ascii_lowercase())
                    }),
                SftpSortCol::Modified => a
                    .modified
                    .unwrap_or(0)
                    .cmp(&b.modified.unwrap_or(0))
                    .then_with(|| {
                        a.name
                            .to_ascii_lowercase()
                            .cmp(&b.name.to_ascii_lowercase())
                    }),
            };
            if asc { ord } else { ord.reverse() }
        });

        self.display_rows = rows;
    }

    fn build_tree_rows(&self) -> Vec<TreeNodeRow> {
        let mut out = Vec::new();
        self.push_tree_node(&mut out, "/", "/", 0);
        out
    }

    fn push_tree_node(&self, out: &mut Vec<TreeNodeRow>, path: &str, name: &str, depth: usize) {
        let expanded = self.expanded_dirs.contains(path);
        let loading = self.loading_tree_dirs.contains(path);
        let cached_children: Option<Vec<&SftpEntry>> = self.dir_cache.get(path).map(|list| {
            list.iter()
                .filter(|e| e.is_dir && (self.show_hidden || !e.name.starts_with('.')))
                .collect()
        });
        let has_known_children = cached_children.as_ref().map(|v| !v.is_empty());

        out.push(TreeNodeRow {
            path: path.to_string(),
            name: name.to_string(),
            depth,
            expanded,
            loading,
            has_known_children,
        });

        if !expanded {
            return;
        }

        if let Some(mut dirs) = cached_children {
            dirs.sort_by(|a, b| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            });
            for d in dirs {
                self.push_tree_node(out, &d.path, &d.name, depth + 1);
            }
        } else if self.current_path != path
            && let Some(next_seg) = next_ancestor_segment(path, &self.current_path)
        {
            // Synthesize the intermediate ancestor path when jumping directly to a deep path
            // whose parents haven't been listed yet.
            let child_path = join_remote_path(path, next_seg);
            self.push_tree_node(out, &child_path, next_seg, depth + 1);
        }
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
        let (norm_host, norm_port) = normalize_sftp_host_and_port(&cfg.host, cfg.port);
        self.editing_server_id = Some(cfg.id.clone());
        self.form_name = cfg.name.clone();
        self.form_host = norm_host;
        self.form_port = norm_port.to_string();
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

fn normalize_remote_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "/" {
        "/".to_string()
    } else {
        let mut s = trimmed.trim_end_matches('/').to_string();
        if !s.starts_with('/') {
            s.insert(0, '/');
        }
        s
    }
}

fn next_ancestor_segment<'a>(parent: &str, target: &'a str) -> Option<&'a str> {
    if parent == "/" {
        return target
            .trim_start_matches('/')
            .split('/')
            .next()
            .filter(|s| !s.is_empty());
    }
    let rest = target.strip_prefix(parent)?.strip_prefix('/')?;
    rest.split('/').next().filter(|s| !s.is_empty())
}

fn classify_entry(entry: &SftpEntry) -> (&'static str, KindTone) {
    if entry.is_dir {
        return if entry.is_symlink {
            ("DIR>", KindTone::Link)
        } else {
            ("DIR", KindTone::Dir)
        };
    }
    if entry.is_symlink {
        return ("LNK", KindTone::Link);
    }
    let ext = entry
        .name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("zip" | "tar" | "gz" | "zst" | "7z" | "rar" | "xz" | "bz2") => {
            ("ZIP", KindTone::Archive)
        }
        Some("jar") => ("JAR", KindTone::Archive),
        Some("mca" | "mcr" | "dat" | "nbt" | "schem" | "litematic") => ("WORLD", KindTone::World),
        Some(
            "json" | "json5" | "toml" | "yml" | "yaml" | "properties" | "cfg" | "conf" | "ini",
        ) => ("CFG", KindTone::Config),
        Some("log" | "txt" | "md") => ("LOG", KindTone::Log),
        _ => ("FILE", KindTone::Plain),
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

fn paint_truncated_text(
    painter: &egui::Painter,
    rect: Rect,
    text: &str,
    font_size: f32,
    color: Color32,
    right_align: bool,
) {
    let mut job = egui::text::LayoutJob::single_section(
        text.to_string(),
        egui::TextFormat {
            font_id: egui::FontId::monospace(font_size),
            color,
            ..Default::default()
        },
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width().max(8.0));
    let galley = painter.layout_job(job);
    let x = if right_align {
        (rect.right() - galley.size().x).max(rect.left())
    } else {
        rect.left()
    };
    let y = rect.center().y - galley.size().y * 0.5;
    painter.galley(Pos2::new(x, y), galley, color);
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
        self.sftp.reset_connection_state();

        let start_path = initial_path_override
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| server.default_remote_path.clone());

        let (norm_host, norm_port) = normalize_sftp_host_and_port(&server.host, server.port);
        let tx = self.tx.clone();
        let ctx_c = ctx.clone();
        self.push_log(format!(
            "SFTP: connecting to {}@{}:{}...",
            server.username, norm_host, norm_port
        ));

        rt.spawn(async move {
            match SftpClient::connect(&norm_host, norm_port, &server.username, creds, policy).await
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

    fn spawn_sftp_list_tree_dir(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        path: String,
    ) {
        let Some(client) = self.sftp.client.clone() else {
            return;
        };
        let norm = normalize_remote_path(&path);
        if self.sftp.loading_tree_dirs.contains(&norm) {
            return;
        }
        self.sftp.loading_tree_dirs.insert(norm.clone());
        let tx = self.tx.clone();
        let ctx_c = ctx.clone();
        rt.spawn(async move {
            let res = client.list_dir(&norm).await;
            let _ = tx.send(ArchiveBgEvent::SftpTreeDirLoaded {
                path: norm,
                result: res.map_err(|e| e.to_string()),
            });
            ctx_c.request_repaint();
        });
    }

    fn navigate_sftp_to(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        path: String,
        push_history: bool,
        force_refresh: bool,
    ) {
        let target = normalize_remote_path(&path);
        if push_history && target != self.sftp.current_path {
            self.sftp.nav_back.push(self.sftp.current_path.clone());
            if self.sftp.nav_back.len() > 64 {
                self.sftp.nav_back.remove(0);
            }
            self.sftp.nav_forward.clear();
        }
        if force_refresh {
            self.sftp.dir_cache.remove(&target);
        } else if let Some(cached) = self.sftp.dir_cache.get(&target).cloned() {
            self.sftp.on_dir_loaded(target, cached);
            return;
        }
        if !self.sftp.loading_dir {
            self.spawn_sftp_list_dir(rt, ctx, target);
        }
    }

    fn open_sftp_archive_modal_for_paths(&mut self, paths_vec: Vec<String>) {
        if paths_vec.is_empty() {
            return;
        }
        let path_set: HashSet<&str> = paths_vec.iter().map(String::as_str).collect();
        let selected_entries: Vec<SftpEntry> = self
            .sftp
            .entries
            .iter()
            .filter(|e| path_set.contains(e.path.as_str()))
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
        let mut sorted = paths_vec;
        sorted.sort();
        self.sftp.archive_selected_paths = sorted;
        self.sftp.show_archive_modal = true;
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

    pub(super) fn handle_sftp_progress(&mut self, ev: SftpProgressEvent) {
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
                let eta_part = mub_core::archive::sftp::format_sftp_eta(
                    bytes_done,
                    bytes_total,
                    bytes_per_sec,
                )
                .map(|s| format!(" · {s}"))
                .unwrap_or_default();
                let cur = if current_file.is_empty() {
                    String::new()
                } else {
                    format!(" · {current_file}")
                };
                let detail = format!(
                    "{files_done}/{files_total} · {} / {} · {mb_s:.1} MB/s{eta_part}{cur}",
                    format_bytes(bytes_done),
                    format_bytes(bytes_total)
                );
                self.restic_active = Some(("SFTP DOWNLOAD".into(), pct, detail));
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
                            self.sftp.reset_connection_state();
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
                        let policy =
                            HostKeyPolicy::CheckKnownHosts(self.sftp.known_hosts.clone());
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

        // Keyboard shortcuts when no text input is focused
        let wants_kbd = ctx.wants_keyboard_input();
        if !wants_kbd && !self.sftp.loading_dir {
            if ctx.input(|i| i.key_pressed(egui::Key::F5)) {
                let cur = self.sftp.current_path.clone();
                self.navigate_sftp_to(rt, ctx, cur, false, true);
            } else if ctx.input(|i| i.key_pressed(egui::Key::Backspace))
                && self.sftp.current_path != "/"
            {
                let p = parent_remote_path(&self.sftp.current_path);
                self.navigate_sftp_to(rt, ctx, p, true, false);
            }
        }

        self.sftp.ensure_display_rows();

        // Connected: Explorer (Tree + File Table) + Action Footer
        theme::term_surface(ui, palette, |ui| {
            // Capture fixed outer width BEFORE entering any ScrollArea so rows never widen the container.
            let outer_w = ui.available_width().max(320.0);
            ui.set_width(outer_w);

            // Navigation & Breadcrumb bar
            let mut nav_target: Option<(String, bool, bool)> = None; // (path, push_history, force_refresh)
            ui.horizontal(|ui| {
                if theme::term_button(
                    ui,
                    palette,
                    "TREE",
                    if self.sftp.show_tree_pane {
                        ButtonTone::Focus
                    } else {
                        ButtonTone::Subtle
                    },
                )
                .on_hover_text("Toggle folder tree sidebar")
                .clicked()
                {
                    self.sftp.show_tree_pane = !self.sftp.show_tree_pane;
                }

                let can_back = !self.sftp.nav_back.is_empty() && !self.sftp.loading_dir;
                if ui
                    .add_enabled(
                        can_back,
                        egui::Button::new(RichText::new("←").monospace().size(12.0)),
                    )
                    .on_hover_text("Back")
                    .clicked()
                    && let Some(prev) = self.sftp.nav_back.pop()
                {
                    self.sftp.nav_forward.push(self.sftp.current_path.clone());
                    nav_target = Some((prev, false, false));
                }

                let can_fwd = !self.sftp.nav_forward.is_empty() && !self.sftp.loading_dir;
                if ui
                    .add_enabled(
                        can_fwd,
                        egui::Button::new(RichText::new("→").monospace().size(12.0)),
                    )
                    .on_hover_text("Forward")
                    .clicked()
                    && let Some(next) = self.sftp.nav_forward.pop()
                {
                    self.sftp.nav_back.push(self.sftp.current_path.clone());
                    nav_target = Some((next, false, false));
                }

                if theme::term_button(ui, palette, "UP", ButtonTone::Subtle)
                    .on_hover_text("Parent folder (Backspace)")
                    .clicked()
                    && !self.sftp.loading_dir
                    && self.sftp.current_path != "/"
                {
                    let p = parent_remote_path(&self.sftp.current_path);
                    nav_target = Some((p, true, false));
                }

                if let Some(srv) = self.sftp.selected_server().cloned()
                    && theme::term_button(ui, palette, "HOME", ButtonTone::Subtle)
                        .on_hover_text(format!("Go to {}", srv.default_remote_path))
                        .clicked()
                    && !self.sftp.loading_dir
                {
                    nav_target = Some((srv.default_remote_path, true, false));
                }

                if theme::term_button(ui, palette, "REFRESH", ButtonTone::Secondary)
                    .on_hover_text("Reload current folder from server (F5)")
                    .clicked()
                    && !self.sftp.loading_dir
                {
                    nav_target = Some((self.sftp.current_path.clone(), false, true));
                }

                // Breadcrumbs OR raw editable path bar
                if self.sftp.editing_path {
                    let edit_w = (ui.available_width() - 120.0).max(140.0);
                    let resp = ui.add_sized(
                        [edit_w, 24.0],
                        egui::TextEdit::singleline(&mut self.sftp.path_input)
                            .font(egui::FontId::monospace(11.5)),
                    );
                    let go_clicked =
                        theme::term_button(ui, palette, "GO", ButtonTone::Focus).clicked();
                    let enter_pressed =
                        resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if (go_clicked || enter_pressed) && !self.sftp.loading_dir {
                        let target = self.sftp.path_input.trim().to_string();
                        if !target.is_empty() {
                            nav_target = Some((target, true, false));
                        }
                        self.sftp.editing_path = false;
                    }
                    if theme::term_button(ui, palette, "×", ButtonTone::Subtle).clicked() {
                        self.sftp.path_input = self.sftp.current_path.clone();
                        self.sftp.editing_path = false;
                    }
                } else {
                    let bar_w = (ui.available_width() - 58.0).max(140.0);
                    let cur_path = self.sftp.current_path.clone();
                    let segments: Vec<&str> =
                        cur_path.split('/').filter(|s| !s.is_empty()).collect();
                    let scroll_w = (bar_w - 18.0).max(100.0);
                    theme::term_box(
                        ui,
                        palette.bg,
                        palette.border_hi,
                        egui::Margin::symmetric(8, 3),
                        |ui| {
                            ui.set_width(scroll_w);
                            egui::ScrollArea::horizontal()
                                .id_salt("sftp_breadcrumbs_scroll")
                                .max_width(scroll_w)
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 4.0;
                                        let root_col = if cur_path == "/" {
                                            palette.focus
                                        } else {
                                            palette.ink
                                        };
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    RichText::new("/")
                                                        .monospace()
                                                        .size(11.5)
                                                        .color(root_col),
                                                )
                                                .frame(false),
                                            )
                                            .clicked()
                                            && cur_path != "/"
                                        {
                                            nav_target = Some(("/".to_string(), true, false));
                                        }

                                        let mut acc = String::new();
                                        for (idx, seg) in segments.iter().enumerate() {
                                            acc.push('/');
                                            acc.push_str(seg);
                                            let is_last = idx + 1 == segments.len();
                                            ui.label(
                                                RichText::new(">")
                                                    .monospace()
                                                    .size(11.0)
                                                    .color(palette.ink_muted),
                                            );
                                            let seg_col = if is_last {
                                                palette.focus
                                            } else {
                                                palette.ink_dim
                                            };
                                            if ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new(*seg)
                                                            .monospace()
                                                            .size(11.5)
                                                            .color(seg_col),
                                                    )
                                                    .frame(false),
                                                )
                                                .clicked()
                                                && !is_last
                                            {
                                                nav_target = Some((acc.clone(), true, false));
                                            }
                                        }
                                    });
                                });
                        },
                    );
                    if theme::term_button(ui, palette, "PATH", ButtonTone::Subtle)
                        .on_hover_text("Type a remote path directly")
                        .clicked()
                    {
                        self.sftp.path_input = self.sftp.current_path.clone();
                        self.sftp.editing_path = true;
                    }
                }
            });

            ui.add_space(4.0);
            // Filter + Selection controls + Stats
            ui.horizontal(|ui| {
                theme::term_search_bar(
                    ui,
                    palette,
                    &mut self.sftp.filter,
                    "/",
                    "filter current folder...",
                    220.0,
                );
                if theme::term_button(
                    ui,
                    palette,
                    if self.sftp.show_hidden {
                        "HIDDEN: ON"
                    } else {
                        "HIDDEN: OFF"
                    },
                    if self.sftp.show_hidden {
                        ButtonTone::Subtle
                    } else {
                        ButtonTone::Warn
                    },
                )
                .on_hover_text("Show or hide dotfiles (e.g. .cache, .fabric)")
                .clicked()
                {
                    self.sftp.show_hidden = !self.sftp.show_hidden;
                    self.sftp.rows_dirty = true;
                }
                if theme::term_button(ui, palette, "ALL", ButtonTone::Subtle).clicked() {
                    self.sftp.ensure_display_rows();
                    for row in &self.sftp.display_rows {
                        self.sftp.selected_paths.insert(row.path.clone());
                    }
                }
                if theme::term_button(ui, palette, "CLEAR", ButtonTone::Subtle).clicked() {
                    self.sftp.selected_paths.clear();
                    self.sftp.last_clicked_row = None;
                }

                let mut dir_count = 0usize;
                let mut file_count = 0usize;
                let mut sel_bytes = 0u64;
                for row in &self.sftp.display_rows {
                    if row.is_dir {
                        dir_count += 1;
                    } else {
                        file_count += 1;
                    }
                    if self.sftp.selected_paths.contains(&row.path) && !row.is_dir {
                        sel_bytes = sel_bytes.saturating_add(row.size);
                    }
                }
                let sel_n = self.sftp.selected_paths.len();
                let stats_text = if sel_bytes > 0 {
                    format!(
                        "{dir_count} dirs · {file_count} files · {sel_n} selected ({})",
                        format_bytes(sel_bytes)
                    )
                } else {
                    format!("{dir_count} dirs · {file_count} files · {sel_n} selected")
                };
                ui.label(
                    RichText::new(stats_text)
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

            // Split Explorer Body (fixed dimensions so nothing expands horizontally!)
            let body_h = (ui.available_height() - 56.0).max(220.0);
            let show_tree = self.sftp.show_tree_pane && outer_w >= 540.0;
            let gap_w = if show_tree { 10.0 } else { 0.0 };
            let tree_w = if show_tree { TREE_PANE_W } else { 0.0 };
            let table_w = (outer_w - tree_w - gap_w).max(240.0);

            let mut toggle_tree_expand: Option<String> = None;
            let mut ctx_archive_paths: Option<Vec<String>> = None;
            let mut ctx_download_paths: Option<Vec<String>> = None;
            let mut ctx_copy_path: Option<String> = None;

            ui.allocate_ui_with_layout(
                Vec2::new(outer_w, body_h),
                egui::Layout::left_to_right(egui::Align::Min),
                |ui| {
                    ui.spacing_mut().item_spacing = Vec2::ZERO;

                    // Left Folder Tree Sidebar
                    if show_tree {
                        let tree_rows = self.sftp.build_tree_rows();
                        ui.allocate_ui_with_layout(
                            Vec2::new(tree_w, body_h),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                theme::term_box(
                                    ui,
                                    palette.bg,
                                    palette.border,
                                    egui::Margin::same(4),
                                    |ui| {
                                        let inner_w = (tree_w - 10.0).max(120.0);
                                        let inner_h = (body_h - 10.0).max(160.0);
                                        ui.set_width(inner_w);
                                        ui.set_height(inner_h);

                                        egui::ScrollArea::vertical()
                                            .id_salt("sftp_tree_scroll")
                                            .auto_shrink([false, false])
                                            .max_height(inner_h)
                                            .show_rows(
                                                ui,
                                                TREE_ROW_H,
                                                tree_rows.len(),
                                                |ui, range| {
                                                    let row_w = (inner_w - 12.0).max(100.0);
                                                    for idx in range {
                                                        let node = &tree_rows[idx];
                                                        let (rect, resp) = ui.allocate_exact_size(
                                                            Vec2::new(row_w, TREE_ROW_H),
                                                            Sense::click(),
                                                        );
                                                        let is_current =
                                                            self.sftp.current_path == node.path;
                                                        let hovered = resp.hovered();

                                                        if ui.is_rect_visible(rect) {
                                                            let p = ui.painter();
                                                            if is_current {
                                                                p.rect_filled(
                                                                    rect,
                                                                    CornerRadius::ZERO,
                                                                    palette.focus_bg,
                                                                );
                                                                p.rect_filled(
                                                                    Rect::from_min_size(
                                                                        rect.min,
                                                                        Vec2::new(
                                                                            2.0,
                                                                            rect.height(),
                                                                        ),
                                                                    ),
                                                                    CornerRadius::ZERO,
                                                                    palette.focus,
                                                                );
                                                            } else if hovered {
                                                                p.rect_filled(
                                                                    rect,
                                                                    CornerRadius::ZERO,
                                                                    palette.surface,
                                                                );
                                                            }

                                                            let indent = (node.depth as f32 * 13.0)
                                                                .min(110.0);
                                                            let chev_x = rect.left() + 4.0 + indent;
                                                            let chev = if node.loading {
                                                                "…"
                                                            } else if node.has_known_children
                                                                == Some(false)
                                                            {
                                                                "·"
                                                            } else if node.expanded {
                                                                "▾"
                                                            } else {
                                                                "▸"
                                                            };
                                                            let chev_col = if node.loading {
                                                                palette.warn
                                                            } else if is_current {
                                                                palette.focus
                                                            } else {
                                                                palette.ink_muted
                                                            };
                                                            let chev_rect = Rect::from_min_size(
                                                                Pos2::new(chev_x, rect.top()),
                                                                Vec2::new(14.0, rect.height()),
                                                            );
                                                            paint_truncated_text(
                                                                p, chev_rect, chev, 11.0, chev_col,
                                                                false,
                                                            );

                                                            let name_x = chev_x + 15.0;
                                                            let name_rect = Rect::from_min_max(
                                                                Pos2::new(name_x, rect.top()),
                                                                Pos2::new(
                                                                    rect.right() - 4.0,
                                                                    rect.bottom(),
                                                                ),
                                                            );
                                                            let name_col = if is_current {
                                                                palette.focus
                                                            } else if hovered {
                                                                palette.ink
                                                            } else {
                                                                palette.ink_dim
                                                            };
                                                            let display = if node.path == "/" {
                                                                "/ (root)"
                                                            } else {
                                                                node.name.as_str()
                                                            };
                                                            paint_truncated_text(
                                                                p, name_rect, display, 11.5,
                                                                name_col, false,
                                                            );
                                                        }

                                                        if resp.clicked() {
                                                            let click_x = resp
                                                                .interact_pointer_pos()
                                                                .map(|p| p.x)
                                                                .unwrap_or(rect.right());
                                                            let indent = (node.depth as f32 * 13.0)
                                                                .min(110.0);
                                                            let chev_limit =
                                                                rect.left() + 4.0 + indent + 18.0;
                                                            if click_x <= chev_limit {
                                                                toggle_tree_expand =
                                                                    Some(node.path.clone());
                                                            } else {
                                                                nav_target = Some((
                                                                    node.path.clone(),
                                                                    true,
                                                                    false,
                                                                ));
                                                            }
                                                        } else if resp.double_clicked() {
                                                            toggle_tree_expand =
                                                                Some(node.path.clone());
                                                        }
                                                    }
                                                },
                                            );
                                    },
                                );
                            },
                        );

                        // Vertical divider
                        let (sep_rect, _) =
                            ui.allocate_exact_size(Vec2::new(gap_w, body_h), Sense::hover());
                        let mid_x = sep_rect.center().x;
                        ui.painter().line_segment(
                            [
                                Pos2::new(mid_x, sep_rect.top()),
                                Pos2::new(mid_x, sep_rect.bottom()),
                            ],
                            Stroke::new(1.0_f32, palette.border),
                        );
                    }

                    // Right Virtualized File Table
                    ui.allocate_ui_with_layout(
                        Vec2::new(table_w, body_h),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_width(table_w);
                            ui.set_height(body_h);

                            let row_w = (table_w - 14.0).max(220.0);
                            let sel_w = 30.0_f32;
                            let kind_w = 54.0_f32;
                            let size_w = 88.0_f32;
                            let mtime_w = 132.0_f32;
                            let action_w = 56.0_f32;
                            let col_gap = 8.0_f32;
                            let name_w = (row_w
                                - sel_w
                                - kind_w
                                - size_w
                                - mtime_w
                                - action_w
                                - col_gap * 5.0)
                                .max(100.0);

                            // Sticky column headers
                            let hdr_h = 24.0;
                            let (hdr_rect, _) =
                                ui.allocate_exact_size(Vec2::new(row_w, hdr_h), Sense::hover());
                            if ui.is_rect_visible(hdr_rect) {
                                let p = ui.painter();
                                p.rect_filled(hdr_rect, CornerRadius::ZERO, palette.bg);
                                p.rect_stroke(
                                    hdr_rect,
                                    CornerRadius::ZERO,
                                    Stroke::new(1.0_f32, palette.border),
                                    StrokeKind::Inside,
                                );
                            }

                            let sort_suffix = |col: SftpSortCol| -> &'static str {
                                if self.sftp.sort_col == col {
                                    if self.sftp.sort_asc { " ▲" } else { " ▼" }
                                } else {
                                    ""
                                }
                            };
                            let mut click_sort: Option<SftpSortCol> = None;

                            let x_sel = hdr_rect.left() + 4.0;
                            let x_kind = x_sel + sel_w + col_gap;
                            let x_name = x_kind + kind_w + col_gap;
                            let x_size = x_name + name_w + col_gap;
                            let x_mtime = x_size + size_w + col_gap;
                            let x_act = x_mtime + mtime_w + col_gap;

                            let mut paint_hdr_btn =
                                |x: f32,
                                 w: f32,
                                 label: String,
                                 col: Option<SftpSortCol>,
                                 right: bool| {
                                    let r = Rect::from_min_size(
                                        Pos2::new(x, hdr_rect.top()),
                                        Vec2::new(w, hdr_h),
                                    );
                                    let resp = ui.interact(
                                        r,
                                        ui.id().with(("sftp_hdr", label.as_str())),
                                        Sense::click(),
                                    );
                                    let active = col.is_some_and(|c| c == self.sftp.sort_col);
                                    let fg = if active {
                                        palette.focus
                                    } else if resp.hovered() && col.is_some() {
                                        palette.ink
                                    } else {
                                        palette.ink_muted
                                    };
                                    paint_truncated_text(ui.painter(), r, &label, 10.5, fg, right);
                                    if resp.clicked()
                                        && let Some(c) = col
                                    {
                                        click_sort = Some(c);
                                    }
                                };

                            paint_hdr_btn(x_sel, sel_w, "SEL".into(), None, false);
                            paint_hdr_btn(
                                x_kind,
                                kind_w,
                                format!("TYPE{}", sort_suffix(SftpSortCol::Kind)),
                                Some(SftpSortCol::Kind),
                                false,
                            );
                            paint_hdr_btn(
                                x_name,
                                name_w,
                                format!("NAME{}", sort_suffix(SftpSortCol::Name)),
                                Some(SftpSortCol::Name),
                                false,
                            );
                            paint_hdr_btn(
                                x_size,
                                size_w,
                                format!("SIZE{}", sort_suffix(SftpSortCol::Size)),
                                Some(SftpSortCol::Size),
                                true,
                            );
                            paint_hdr_btn(
                                x_mtime,
                                mtime_w,
                                format!("MODIFIED{}", sort_suffix(SftpSortCol::Modified)),
                                Some(SftpSortCol::Modified),
                                true,
                            );
                            paint_hdr_btn(x_act, action_w, String::new(), None, false);

                            if let Some(col) = click_sort {
                                if self.sftp.sort_col == col {
                                    self.sftp.sort_asc = !self.sftp.sort_asc;
                                } else {
                                    self.sftp.sort_col = col;
                                    self.sftp.sort_asc = true;
                                }
                                self.sftp.rows_dirty = true;
                                self.sftp.ensure_display_rows();
                            }

                            ui.add_space(2.0);
                            let scroll_h = (body_h - hdr_h - 4.0).max(140.0);
                            let total_rows = self.sftp.display_rows.len();

                            if total_rows == 0 {
                                ui.allocate_ui_with_layout(
                                    Vec2::new(table_w, scroll_h),
                                    egui::Layout::top_down(egui::Align::Center),
                                    |ui| {
                                        ui.add_space(36.0);
                                        let empty_msg = if self.sftp.loading_dir {
                                            "Listing remote directory..."
                                        } else if !self.sftp.filter.trim().is_empty() {
                                            "No entries match the current filter."
                                        } else {
                                            "This remote folder is empty."
                                        };
                                        ui.label(
                                            RichText::new(empty_msg)
                                                .monospace()
                                                .size(11.5)
                                                .color(palette.ink_muted),
                                        );
                                    },
                                );
                            } else {
                                let shift_down = ui.input(|i| i.modifiers.shift);
                                egui::ScrollArea::vertical()
                                    .id_salt("sftp_file_browser_scroll")
                                    .auto_shrink([false, false])
                                    .max_height(scroll_h)
                                    .show_rows(ui, TABLE_ROW_H, total_rows, |ui, range| {
                                        for row_idx in range {
                                            let row = &self.sftp.display_rows[row_idx];
                                            let selected =
                                                self.sftp.selected_paths.contains(&row.path);
                                            let (rect, resp) = ui.allocate_exact_size(
                                                Vec2::new(row_w, TABLE_ROW_H),
                                                Sense::click(),
                                            );
                                            let open_rect = Rect::from_min_size(
                                                Pos2::new(x_act, rect.top() + 3.0),
                                                Vec2::new(action_w - 4.0, TABLE_ROW_H - 6.0),
                                            );
                                            let open_resp = if row.is_dir {
                                                Some(ui.interact(
                                                    open_rect,
                                                    ui.id().with(("sftp_open", row_idx)),
                                                    Sense::click(),
                                                ))
                                            } else {
                                                None
                                            };

                                            if ui.is_rect_visible(rect) {
                                                let p = ui.painter();
                                                let row_bg = if selected {
                                                    palette.focus_bg
                                                } else if resp.hovered() {
                                                    palette.raised
                                                } else if row_idx % 2 == 1 {
                                                    palette.panel
                                                } else {
                                                    Color32::TRANSPARENT
                                                };
                                                if row_bg.a() > 0 {
                                                    p.rect_filled(rect, CornerRadius::ZERO, row_bg);
                                                }
                                                if selected {
                                                    p.rect_filled(
                                                        Rect::from_min_size(
                                                            rect.min,
                                                            Vec2::new(2.0, rect.height()),
                                                        ),
                                                        CornerRadius::ZERO,
                                                        palette.focus,
                                                    );
                                                }

                                                // Checkbox indicator
                                                let chk_rect = Rect::from_min_size(
                                                    Pos2::new(x_sel, rect.top()),
                                                    Vec2::new(sel_w, TABLE_ROW_H),
                                                );
                                                paint_truncated_text(
                                                    p,
                                                    chk_rect,
                                                    if selected { "[×]" } else { "[ ]" },
                                                    11.5,
                                                    if selected {
                                                        palette.focus
                                                    } else {
                                                        palette.ink_muted
                                                    },
                                                    false,
                                                );

                                                // Kind badge
                                                let badge_col = row.kind_tone.color(palette);
                                                let badge_rect = Rect::from_min_size(
                                                    Pos2::new(x_kind, rect.top() + 4.0),
                                                    Vec2::new(kind_w - 4.0, TABLE_ROW_H - 8.0),
                                                );
                                                p.rect_filled(
                                                    badge_rect,
                                                    CornerRadius::ZERO,
                                                    palette.bg,
                                                );
                                                p.rect_stroke(
                                                    badge_rect,
                                                    CornerRadius::ZERO,
                                                    Stroke::new(1.0_f32, badge_col),
                                                    StrokeKind::Inside,
                                                );
                                                let b_galley = p.layout_no_wrap(
                                                    row.kind_badge.to_string(),
                                                    egui::FontId::monospace(10.0),
                                                    badge_col,
                                                );
                                                p.galley(
                                                    Pos2::new(
                                                        badge_rect.center().x
                                                            - b_galley.size().x * 0.5,
                                                        badge_rect.center().y
                                                            - b_galley.size().y * 0.5,
                                                    ),
                                                    b_galley,
                                                    badge_col,
                                                );

                                                // Left-aligned truncated filename
                                                let name_rect = Rect::from_min_size(
                                                    Pos2::new(x_name, rect.top()),
                                                    Vec2::new(name_w, TABLE_ROW_H),
                                                );
                                                let name_col = if row.is_dir || selected {
                                                    palette.ink
                                                } else {
                                                    palette.ink_dim
                                                };
                                                paint_truncated_text(
                                                    p, name_rect, &row.name, 12.0, name_col, false,
                                                );

                                                // Right-aligned size & modified
                                                let size_rect = Rect::from_min_size(
                                                    Pos2::new(x_size, rect.top()),
                                                    Vec2::new(size_w, TABLE_ROW_H),
                                                );
                                                paint_truncated_text(
                                                    p,
                                                    size_rect,
                                                    &row.size_label,
                                                    11.0,
                                                    palette.ink_muted,
                                                    true,
                                                );

                                                let mtime_rect = Rect::from_min_size(
                                                    Pos2::new(x_mtime, rect.top()),
                                                    Vec2::new(mtime_w, TABLE_ROW_H),
                                                );
                                                paint_truncated_text(
                                                    p,
                                                    mtime_rect,
                                                    &row.mtime_label,
                                                    11.0,
                                                    palette.ink_muted,
                                                    true,
                                                );

                                                // OPEN action chip for directories
                                                if let Some(ref or) = open_resp {
                                                    let hov = or.hovered();
                                                    p.rect_filled(
                                                        open_rect,
                                                        CornerRadius::ZERO,
                                                        if hov {
                                                            palette.focus
                                                        } else {
                                                            palette.surface
                                                        },
                                                    );
                                                    p.rect_stroke(
                                                        open_rect,
                                                        CornerRadius::ZERO,
                                                        Stroke::new(
                                                            1.0_f32,
                                                            if hov {
                                                                palette.focus
                                                            } else {
                                                                palette.border_hi
                                                            },
                                                        ),
                                                        StrokeKind::Inside,
                                                    );
                                                    let og = p.layout_no_wrap(
                                                        "OPEN".to_string(),
                                                        egui::FontId::monospace(10.0),
                                                        if hov {
                                                            palette.on_solid()
                                                        } else {
                                                            palette.ink_dim
                                                        },
                                                    );
                                                    p.galley(
                                                        Pos2::new(
                                                            open_rect.center().x
                                                                - og.size().x * 0.5,
                                                            open_rect.center().y
                                                                - og.size().y * 0.5,
                                                        ),
                                                        og,
                                                        palette.ink,
                                                    );
                                                }
                                            }

                                            // Interactions
                                            if open_resp.as_ref().is_some_and(|r| r.clicked())
                                                || (row.is_dir && resp.double_clicked())
                                            {
                                                nav_target = Some((row.path.clone(), true, false));
                                            } else if resp.clicked() {
                                                if shift_down
                                                    && let Some(anchor) = self.sftp.last_clicked_row
                                                    && anchor < self.sftp.display_rows.len()
                                                {
                                                    let lo = anchor.min(row_idx);
                                                    let hi = anchor.max(row_idx);
                                                    for i in lo..=hi {
                                                        self.sftp.selected_paths.insert(
                                                            self.sftp.display_rows[i].path.clone(),
                                                        );
                                                    }
                                                } else if selected {
                                                    self.sftp.selected_paths.remove(&row.path);
                                                } else {
                                                    self.sftp
                                                        .selected_paths
                                                        .insert(row.path.clone());
                                                }
                                                self.sftp.last_clicked_row = Some(row_idx);
                                            }

                                            // Context Menu
                                            let row_path = row.path.clone();
                                            let row_is_dir = row.is_dir;
                                            resp.context_menu(|ui| {
                                                if row_is_dir && ui.button("Open Folder").clicked()
                                                {
                                                    nav_target =
                                                        Some((row_path.clone(), true, false));
                                                    ui.close_menu();
                                                }
                                                let targets: Vec<String> =
                                                    if self.sftp.selected_paths.contains(&row_path)
                                                    {
                                                        self.sftp
                                                            .selected_paths
                                                            .iter()
                                                            .cloned()
                                                            .collect()
                                                    } else {
                                                        vec![row_path.clone()]
                                                    };
                                                if self.active_repo().is_some()
                                                    && !self.job_running
                                                    && ui
                                                        .button(format!(
                                                            "Download & Archive ({})",
                                                            targets.len()
                                                        ))
                                                        .clicked()
                                                {
                                                    ctx_archive_paths = Some(targets.clone());
                                                    ui.close_menu();
                                                }
                                                if !self.job_running
                                                    && ui
                                                        .button(format!(
                                                            "Download to Folder... ({})",
                                                            targets.len()
                                                        ))
                                                        .clicked()
                                                {
                                                    ctx_download_paths = Some(targets);
                                                    ui.close_menu();
                                                }
                                                if theme::term_button(
                                                    ui,
                                                    palette,
                                                    "COPY REMOTE PATH",
                                                    ButtonTone::Subtle,
                                                )
                                                .clicked()
                                                {
                                                    ctx_copy_path = Some(row_path.clone());
                                                    ui.close_menu();
                                                }
                                                if theme::term_button(
                                                    ui,
                                                    palette,
                                                    "REFRESH FOLDER",
                                                    ButtonTone::Subtle,
                                                )
                                                .clicked()
                                                {
                                                    nav_target = Some((
                                                        self.sftp.current_path.clone(),
                                                        false,
                                                        true,
                                                    ));
                                                    ui.close_menu();
                                                }
                                            });
                                        }
                                    });
                            }
                        },
                    );
                },
            );

            if let Some(tree_path) = toggle_tree_expand {
                if self.sftp.expanded_dirs.contains(&tree_path) {
                    self.sftp.expanded_dirs.remove(&tree_path);
                } else {
                    self.sftp.expanded_dirs.insert(tree_path.clone());
                    if !self.sftp.dir_cache.contains_key(&tree_path) {
                        self.spawn_sftp_list_tree_dir(rt, ctx, tree_path);
                    }
                }
            }

            if let Some((dir, push_hist, force_refresh)) = nav_target {
                self.navigate_sftp_to(rt, ctx, dir, push_hist, force_refresh);
            }

            if let Some(p) = ctx_copy_path {
                ctx.copy_text(p.clone());
                actions.push(ArchiveAction::Toast(
                    ToastTone::Focus,
                    format!("Copied {p}"),
                ));
            }
            if let Some(targets) = ctx_archive_paths {
                self.open_sftp_archive_modal_for_paths(targets);
            }
            if let Some(targets) = ctx_download_paths {
                self.sftp.selected_paths = targets.into_iter().collect();
                let default_dir = paths.root.display().to_string();
                self.spawn_pick_folder(rt, ctx, FolderPickTarget::SftpDownloadDest, &default_dir);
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
                    let paths_vec: Vec<String> =
                        self.sftp.selected_paths.iter().cloned().collect();
                    self.open_sftp_archive_modal_for_paths(paths_vec);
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
                    RichText::new("Click to select · Shift+Click range · Double-click folder to open · Right-click for actions")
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
                            RichText::new("HOST (e.g. uk28.wisehosting.com or sftp://host:2022)")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        let host_resp = ui.add_sized(
                            [330.0, 24.0],
                            egui::TextEdit::singleline(&mut self.sftp.form_host)
                                .hint_text("sftp.example.com or 192.168.1.10"),
                        );
                        // Automatically extract host & port if user pastes an sftp:// URI or host:port
                        if host_resp.changed()
                            && (self.sftp.form_host.contains("://")
                                || self.sftp.form_host.contains('@'))
                        {
                            let cur_port = self.sftp.form_port.trim().parse::<u16>().unwrap_or(22);
                            let (nh, np) =
                                normalize_sftp_host_and_port(&self.sftp.form_host, cur_port);
                            if !nh.is_empty() {
                                self.sftp.form_host = nh;
                                self.sftp.form_port = np.to_string();
                            }
                        }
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
                        let raw_port = self.sftp.form_port.trim().parse::<u16>().unwrap_or(22);
                        let (host, port) =
                            normalize_sftp_host_and_port(&self.sftp.form_host, raw_port);
                        let name = if self.sftp.form_name.trim().is_empty() {
                            host.clone()
                        } else {
                            self.sftp.form_name.trim().to_string()
                        };
                        let mut cfg = SftpServerConfig::new(
                            name,
                            host,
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
                    "One snapshot per ZIP or Day_* folder",
                );

                if !self.sftp.archive_single_mode {
                    ui.label("Dated ZIPs are archived oldest first and continue the repository’s day numbering.");
                }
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
