use std::collections::{HashSet, VecDeque};

use eframe::egui::{self, RichText};
use mub_core::manhattan_engine::fleet::submit_job_msg;
use mub_core::manhattan_engine::project::{SectionSpec, split_box_sections};
use mub_core::manhattan_engine::work::Box3;
use mub_core::manhattan_engine::{
    BotRunConfig, BotRunState, BotStatusSnapshot, EngineMode, fast_from_env, parse_server_addr,
    set_fast,
};
use mub_core::{
    Account, AccountRole, AppPaths, BOT_START_SPACING, ManhattanCommitRef, ManhattanInstalledBuild,
    ManhattanSettings, MsaAuthClient, account_to_bot_identity, build_manhattan_from_github,
    delete_manhattan_build, detect_local_cargo, list_installed_manhattan_builds,
    list_manhattan_branches, list_manhattan_commits, manhattan_identity_refresh,
    resolve_manhattan_build,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;

use crate::app::{ActiveView, BgEvent, MubApp, ToastTone};
use crate::widgets::theme::{self, ButtonTone, Palette};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManhattanSubTab {
    Bots,
    Studio,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManhattanAccountFilter {
    All,
    Bots,
    Msa,
    Offline,
}

enum ManhattanSourceEvent {
    CargoDetected(Option<String>),
    RefsLoaded {
        branches: Result<Vec<String>, String>,
        commits: Result<Vec<ManhattanCommitRef>, String>,
    },
    BuildLog(String),
    BuildFinished(Result<ManhattanInstalledBuild, String>),
    ExtLog(String),
    ExtExited(String),
}

pub struct ManhattanViewState {
    pub sub_tab: ManhattanSubTab,
    pub filter: ManhattanAccountFilter,
    pub settings: ManhattanSettings,
    pub selected_accounts: HashSet<String>,
    pub log_account_id: Option<String>,
    pub studio_status: String,

    // Upstream GitHub version / commit selector & cached builds
    pub show_source_drawer: bool,
    pub installed_builds: Vec<ManhattanInstalledBuild>,
    pub branches: Vec<String>,
    pub commits: Vec<ManhattanCommitRef>,
    pub selected_ref: String,
    pub selected_ref_msg: String,
    pub loading_refs: bool,
    pub building: bool,
    pub cargo_version: Option<String>,
    cargo_checked: bool,
    pub source_logs: VecDeque<String>,
    pub ext_running: bool,
    ext_kill_tx: Option<tokio::sync::watch::Sender<bool>>,
    src_tx: mpsc::UnboundedSender<ManhattanSourceEvent>,
    src_rx: mpsc::UnboundedReceiver<ManhattanSourceEvent>,
}

impl ManhattanViewState {
    pub fn load(paths: &AppPaths) -> Self {
        let mut settings = ManhattanSettings::load(&paths.manhattan_file()).unwrap_or_default();
        // MANHATTAN_FAST, if set, wins at the start; the switch works after that.
        settings.fast_mode = fast_from_env().unwrap_or(settings.fast_mode);
        set_fast(settings.fast_mode);
        let selected_accounts = settings.selected_accounts.iter().cloned().collect();
        let installed_builds = list_installed_manhattan_builds(paths);
        let (src_tx, src_rx) = mpsc::unbounded_channel();
        Self {
            sub_tab: ManhattanSubTab::Bots,
            filter: ManhattanAccountFilter::All,
            settings,
            selected_accounts,
            log_account_id: None,
            studio_status: String::new(),
            show_source_drawer: false,
            installed_builds,
            branches: Vec::new(),
            commits: Vec::new(),
            selected_ref: String::new(),
            selected_ref_msg: String::new(),
            loading_refs: false,
            building: false,
            cargo_version: None,
            cargo_checked: false,
            source_logs: VecDeque::with_capacity(400),
            ext_running: false,
            ext_kill_tx: None,
            src_tx,
            src_rx,
        }
    }

    fn push_source_log(&mut self, line: impl Into<String>) {
        if self.source_logs.len() >= 400 {
            self.source_logs.pop_front();
        }
        self.source_logs.push_back(line.into());
    }

    pub fn save(&mut self, paths: &AppPaths) {
        self.settings.selected_accounts = self.selected_accounts.iter().cloned().collect();
        self.settings.selected_accounts.sort();
        let _ = self.settings.save(&paths.manhattan_file());
    }
}

impl MubApp {
    fn drain_manhattan_source_events(&mut self) {
        let mut save_needed = false;
        while let Ok(ev) = self.manhattan_view.src_rx.try_recv() {
            match ev {
                ManhattanSourceEvent::CargoDetected(v) => {
                    self.manhattan_view.cargo_version = v;
                }
                ManhattanSourceEvent::RefsLoaded { branches, commits } => {
                    self.manhattan_view.loading_refs = false;
                    match branches {
                        Ok(b) => self.manhattan_view.branches = b,
                        Err(e) => self
                            .manhattan_view
                            .push_source_log(format!("Branches: {e}")),
                    }
                    match commits {
                        Ok(c) => {
                            if self.manhattan_view.selected_ref.is_empty()
                                && let Some(first) = c.first()
                            {
                                self.manhattan_view.selected_ref = first.short_sha.clone();
                                self.manhattan_view.selected_ref_msg = first.message.clone();
                            }
                            self.manhattan_view.commits = c;
                        }
                        Err(e) => {
                            self.manhattan_view.push_source_log(format!("Commits: {e}"));
                            self.push_toast(ToastTone::Warn, e);
                        }
                    }
                }
                ManhattanSourceEvent::BuildLog(line) => {
                    self.manhattan_view.push_source_log(line);
                }
                ManhattanSourceEvent::BuildFinished(res) => {
                    self.manhattan_view.building = false;
                    match res {
                        Ok(build) => {
                            let id = build.id.clone();
                            self.manhattan_view.installed_builds =
                                list_installed_manhattan_builds(&self.paths);
                            self.manhattan_view.settings.engine_source = format!("build:{id}");
                            save_needed = true;
                            self.push_toast(
                                ToastTone::Mr,
                                format!("Built & selected Manhattan {id}"),
                            );
                        }
                        Err(e) => {
                            self.manhattan_view
                                .push_source_log(format!("BUILD FAILED: {e}"));
                            self.push_toast(ToastTone::Danger, format!("Build failed: {e}"));
                        }
                    }
                }
                ManhattanSourceEvent::ExtLog(line) => {
                    self.manhattan_view.push_source_log(line);
                }
                ManhattanSourceEvent::ExtExited(msg) => {
                    self.manhattan_view.ext_running = false;
                    self.manhattan_view.ext_kill_tx = None;
                    self.manhattan_view.push_source_log(msg);
                }
            }
        }
        if save_needed {
            self.manhattan_view.save(&self.paths);
        }
    }

    pub fn ui_manhattan(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, palette: &Palette) {
        self.drain_manhattan_source_events();
        if !self.manhattan_view.cargo_checked {
            self.manhattan_view.cargo_checked = true;
            let tx = self.manhattan_view.src_tx.clone();
            let ctx_c = ctx.clone();
            self.rt.spawn(async move {
                let v = detect_local_cargo().await;
                let _ = tx.send(ManhattanSourceEvent::CargoDetected(v));
                ctx_c.request_repaint();
            });
        }

        let running =
            self.manhattan_mgr.running_count() + usize::from(self.manhattan_view.ext_running);
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.set_max_width((ui.available_width() - 320.0).max(180.0));
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("MANHATTAN")
                            .monospace()
                            .size(16.0)
                            .strong()
                            .color(palette.ink),
                    );
                    ui.label(
                        RichText::new(format!("[{running:02} LIVE]"))
                            .monospace()
                            .size(13.0)
                            .strong()
                            .color(if running > 0 {
                                palette.mr
                            } else {
                                palette.ink_muted
                            }),
                    );
                });
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Native Rust 26.3 headless workers using MUB accounts + offline excavation studio.",
                        )
                        .monospace()
                        .size(11.5)
                        .color(palette.ink_muted),
                    )
                    .truncate(),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::term_button(
                    ui,
                    palette,
                    "EXCAVATION STUDIO",
                    if self.manhattan_view.sub_tab == ManhattanSubTab::Studio {
                        ButtonTone::Focus
                    } else {
                        ButtonTone::Secondary
                    },
                )
                .clicked()
                {
                    self.manhattan_view.sub_tab = ManhattanSubTab::Studio;
                }
                if theme::term_button(
                    ui,
                    palette,
                    "RUST BOTS",
                    if self.manhattan_view.sub_tab == ManhattanSubTab::Bots {
                        ButtonTone::Focus
                    } else {
                        ButtonTone::Secondary
                    },
                )
                .clicked()
                {
                    self.manhattan_view.sub_tab = ManhattanSubTab::Bots;
                }
            });
        });
        theme::term_divider(ui, palette);
        ui.add_space(4.0);

        match self.manhattan_view.sub_tab {
            ManhattanSubTab::Bots => self.ui_manhattan_bots(ui, ctx, palette),
            ManhattanSubTab::Studio => self.ui_manhattan_studio(ui, palette),
        }
    }

    fn ui_manhattan_bots(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, palette: &Palette) {
        let mut settings_dirty = false;
        let bot_snapshots = self.manhattan_mgr.snapshots();
        let mut launch_list: Vec<Account> = Vec::new();
        let mut stop_ids: Vec<String> = Vec::new();
        let mut stop_all_clicked = false;
        let mut refresh_refs = false;
        let mut build_ref: Option<(String, String)> = None;
        let mut delete_build_id: Option<String> = None;

        // Engine Version / Commit Selector Bar
        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("ENGINE:")
                        .monospace()
                        .size(11.5)
                        .strong()
                        .color(palette.ink_dim),
                );
                let active_label = if self.manhattan_view.settings.engine_source == "builtin" {
                    format!("Built-in (v{})", env!("CARGO_PKG_VERSION"))
                } else {
                    let id = self
                        .manhattan_view
                        .settings
                        .engine_source
                        .strip_prefix("build:")
                        .unwrap_or(&self.manhattan_view.settings.engine_source);
                    format!("GitHub ({id})")
                };
                egui::ComboBox::from_id_salt("manhattan_engine_source")
                    .selected_text(RichText::new(&active_label).monospace().size(11.5))
                    .show_ui(ui, |ui| {
                        let builtin_lbl = format!("Built-in (v{})", env!("CARGO_PKG_VERSION"));
                        if ui
                            .selectable_value(
                                &mut self.manhattan_view.settings.engine_source,
                                "builtin".to_string(),
                                builtin_lbl,
                            )
                            .changed()
                        {
                            settings_dirty = true;
                        }
                        for b in &self.manhattan_view.installed_builds {
                            let val = format!("build:{}", b.id);
                            let lbl = if b.message.is_empty() {
                                format!("GH {} ({})", b.id, b.git_ref)
                            } else {
                                let short: String = b.message.chars().take(42).collect();
                                format!("GH {} · {}", b.id, short)
                            };
                            if ui
                                .selectable_value(
                                    &mut self.manhattan_view.settings.engine_source,
                                    val,
                                    lbl,
                                )
                                .changed()
                            {
                                settings_dirty = true;
                            }
                        }
                    });

                if self.manhattan_view.settings.engine_source != "builtin"
                    && theme::term_button(ui, palette, "DEL", ButtonTone::Danger)
                        .on_hover_text("Delete this cached GitHub build")
                        .clicked()
                {
                    delete_build_id = Some(self.manhattan_view.settings.engine_source.clone());
                }

                let drawer_lbl = if self.manhattan_view.show_source_drawer {
                    "▾ BUILD FROM GH"
                } else {
                    "▸ BUILD FROM GH"
                };
                if theme::term_button(
                    ui,
                    palette,
                    drawer_lbl,
                    if self.manhattan_view.show_source_drawer || self.manhattan_view.building {
                        ButtonTone::Focus
                    } else {
                        ButtonTone::Secondary
                    },
                )
                .clicked()
                {
                    self.manhattan_view.show_source_drawer =
                        !self.manhattan_view.show_source_drawer;
                    if self.manhattan_view.show_source_drawer
                        && self.manhattan_view.commits.is_empty()
                        && !self.manhattan_view.loading_refs
                    {
                        refresh_refs = true;
                    }
                }

                if self.manhattan_view.building {
                    ui.label(
                        RichText::new("BUILDING...")
                            .monospace()
                            .size(11.0)
                            .strong()
                            .color(palette.warn),
                    );
                } else if self.manhattan_view.ext_running {
                    ui.label(
                        RichText::new("EXTERNAL WORKER LIVE")
                            .monospace()
                            .size(11.0)
                            .strong()
                            .color(palette.mr),
                    );
                } else if let Some(cv) = &self.manhattan_view.cargo_version {
                    ui.label(
                        RichText::new(cv)
                            .monospace()
                            .size(10.5)
                            .color(palette.ink_muted),
                    );
                } else {
                    ui.label(
                        RichText::new("no cargo detected")
                            .monospace()
                            .size(10.5)
                            .color(palette.warn),
                    );
                }
            });

            if self.manhattan_view.show_source_drawer {
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("REPO:")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut self.manhattan_view.settings.gh_repo)
                                .desired_width(195.0)
                                .font(egui::FontId::monospace(11.5)),
                        )
                        .changed()
                    {
                        settings_dirty = true;
                    }
                    ui.label(
                        RichText::new("BRANCH:")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    if self.manhattan_view.branches.is_empty() {
                        if ui
                            .add(
                                egui::TextEdit::singleline(
                                    &mut self.manhattan_view.settings.gh_branch,
                                )
                                .desired_width(165.0)
                                .font(egui::FontId::monospace(11.5)),
                            )
                            .changed()
                        {
                            settings_dirty = true;
                        }
                    } else {
                        let cur_br = self.manhattan_view.settings.gh_branch.clone();
                        egui::ComboBox::from_id_salt("manhattan_gh_branch")
                            .selected_text(RichText::new(&cur_br).monospace().size(11.5))
                            .show_ui(ui, |ui| {
                                for br in &self.manhattan_view.branches {
                                    if ui
                                        .selectable_value(
                                            &mut self.manhattan_view.settings.gh_branch,
                                            br.clone(),
                                            br,
                                        )
                                        .changed()
                                    {
                                        settings_dirty = true;
                                        refresh_refs = true;
                                    }
                                }
                            });
                    }
                    if theme::term_button(
                        ui,
                        palette,
                        if self.manhattan_view.loading_refs {
                            "LOADING..."
                        } else {
                            "REFRESH REFS"
                        },
                        ButtonTone::Secondary,
                    )
                    .clicked()
                        && !self.manhattan_view.loading_refs
                    {
                        refresh_refs = true;
                    }
                });

                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("COMMIT / REF:")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    if !self.manhattan_view.commits.is_empty() {
                        let preview = if self.manhattan_view.selected_ref.is_empty() {
                            "select commit...".to_string()
                        } else {
                            self.manhattan_view.selected_ref.clone()
                        };
                        egui::ComboBox::from_id_salt("manhattan_gh_commit")
                            .selected_text(RichText::new(&preview).monospace().size(11.5))
                            .width(310.0)
                            .show_ui(ui, |ui| {
                                for c in &self.manhattan_view.commits {
                                    let short_msg: String = c.message.chars().take(48).collect();
                                    let lbl =
                                        format!("{} · {} · {}", c.short_sha, c.date, short_msg);
                                    if ui
                                        .selectable_label(
                                            self.manhattan_view.selected_ref == c.short_sha
                                                || self.manhattan_view.selected_ref == c.sha,
                                            lbl,
                                        )
                                        .clicked()
                                    {
                                        self.manhattan_view.selected_ref = c.short_sha.clone();
                                        self.manhattan_view.selected_ref_msg = c.message.clone();
                                    }
                                }
                            });
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut self.manhattan_view.selected_ref)
                            .desired_width(120.0)
                            .hint_text("SHA / tag / branch")
                            .font(egui::FontId::monospace(11.5)),
                    );
                    let can_build = !self.manhattan_view.building
                        && !self.manhattan_view.selected_ref.trim().is_empty();
                    if ui
                        .add_enabled(
                            can_build,
                            egui::Button::new(
                                RichText::new("BUILD & USE").monospace().size(11.5).strong(),
                            ),
                        )
                        .clicked()
                    {
                        build_ref = Some((
                            self.manhattan_view.selected_ref.trim().to_string(),
                            self.manhattan_view.selected_ref_msg.clone(),
                        ));
                    }
                });
                ui.label(
                    RichText::new("Builds rust/engine straight from GitHub into shared/manhattan/builds/. External upstream builds run offline worker <port> <names>.")
                        .monospace()
                        .size(10.0)
                        .color(palette.ink_muted),
                );
            }
        });
        ui.add_space(6.0);

        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("SERVER:")
                        .monospace()
                        .size(11.5)
                        .strong()
                        .color(palette.ink_dim),
                );
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.manhattan_view.settings.server_addr)
                        .desired_width(210.0)
                        .hint_text("127.0.0.1:25565")
                        .font(egui::FontId::monospace(12.0)),
                );
                if resp.changed() {
                    settings_dirty = true;
                }

                ui.label(
                    RichText::new("MODE:")
                        .monospace()
                        .size(11.5)
                        .strong()
                        .color(palette.ink_dim),
                );
                let mut mode = self.manhattan_view.settings.mode;
                if theme::term_button(
                    ui,
                    palette,
                    "FLEET WORKER",
                    if mode == EngineMode::Worker {
                        ButtonTone::Focus
                    } else {
                        ButtonTone::Secondary
                    },
                )
                .clicked()
                {
                    mode = EngineMode::Worker;
                    self.manhattan_view.settings.mode = mode;
                    settings_dirty = true;
                }
                if theme::term_button(
                    ui,
                    palette,
                    "CONNECT ONLY",
                    if mode == EngineMode::JoinOnly {
                        ButtonTone::Focus
                    } else {
                        ButtonTone::Secondary
                    },
                )
                .clicked()
                {
                    mode = EngineMode::JoinOnly;
                    self.manhattan_view.settings.mode = mode;
                    settings_dirty = true;
                }

                ui.label(
                    RichText::new("FAST MODE:")
                        .monospace()
                        .size(11.5)
                        .strong()
                        .color(palette.ink_dim),
                );
                for (on, label, hint) in [
                    (
                        true,
                        "ON",
                        "Bots dig, place and move faster than a normal client can. Not for servers with an anti-cheat.",
                    ),
                    (false, "OFF", "Bots keep to the speed of a normal client."),
                ] {
                    let active = self.manhattan_view.settings.fast_mode == on;
                    let tone = if active {
                        ButtonTone::Focus
                    } else {
                        ButtonTone::Secondary
                    };
                    if theme::term_button(ui, palette, label, tone)
                        .on_hover_text(hint)
                        .clicked()
                        && !active
                    {
                        self.manhattan_view.settings.fast_mode = on;
                        settings_dirty = true;
                        set_fast(on);
                        let msg = if self.manhattan_view.ext_running {
                            "Fast mode changed. Restart the external worker to apply it there."
                        } else if on {
                            "Fast mode on, for running bots too."
                        } else {
                            "Fast mode off, for running bots too."
                        };
                        self.push_toast(ToastTone::Bot, msg);
                    }
                }

                ui.label(
                    RichText::new("TAGS:")
                        .monospace()
                        .size(11.5)
                        .strong()
                        .color(palette.ink_dim),
                );
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut self.manhattan_view.settings.tags)
                            .desired_width(110.0)
                            .hint_text("mub")
                            .font(egui::FontId::monospace(12.0)),
                    )
                    .changed()
                {
                    settings_dirty = true;
                }
            });

            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                let idle_accounts: Vec<_> = self
                    .accounts
                    .accounts
                    .iter()
                    .filter(|account| {
                        !bot_snapshots
                            .iter()
                            .any(|bot| bot.account_id == account.id && bot.state.is_active())
                    })
                    .collect();
                let selected: Vec<_> = idle_accounts
                    .iter()
                    .copied()
                    .filter(|account| self.manhattan_view.selected_accounts.contains(&account.id))
                    .collect();
                let bots: Vec<_> = idle_accounts
                    .into_iter()
                    .filter(|account| account.role == AccountRole::Bot)
                    .collect();
                for (label, accounts, tone) in [
                    ("Start selected", selected, ButtonTone::Bot),
                    ("Start available bots", bots, ButtonTone::Player),
                ] {
                    if !accounts.is_empty()
                        && theme::term_button(
                            ui,
                            palette,
                            &format!("{label} ({})", accounts.len()),
                            tone,
                        )
                        .clicked()
                    {
                        launch_list.extend(accounts.into_iter().cloned());
                    }
                }
                let running = self.manhattan_mgr.running_count();
                if running > 0
                    && theme::term_button(
                        ui,
                        palette,
                        &format!("Stop all ({running})"),
                        ButtonTone::Danger,
                    )
                    .clicked()
                {
                    stop_all_clicked = true;
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    for (flt, lbl) in [
                        (ManhattanAccountFilter::Offline, "OFFLINE"),
                        (ManhattanAccountFilter::Msa, "MSA"),
                        (ManhattanAccountFilter::Bots, "BOTS"),
                        (ManhattanAccountFilter::All, "ALL"),
                    ] {
                        if theme::term_button(
                            ui,
                            palette,
                            lbl,
                            if self.manhattan_view.filter == flt {
                                ButtonTone::Focus
                            } else {
                                ButtonTone::Subtle
                            },
                        )
                        .clicked()
                        {
                            self.manhattan_view.filter = flt;
                        }
                    }
                });
            });
        });

        ui.add_space(6.0);

        ui.collapsing("Viewer settings · new windows", |ui| {
            let s = &mut self.manhattan_view.settings;
            settings_dirty |= ui
                .add(egui::Slider::new(&mut s.view_radius, 1..=12).text("Chunk radius"))
                .changed();
            settings_dirty |= ui
                .add(egui::Slider::new(&mut s.view_fps, 1..=144).text("Focused FPS"))
                .changed();
            settings_dirty |= ui
                .add(egui::Slider::new(&mut s.view_background, 1..=60).text("Background FPS"))
                .changed();
        });
        let snapshots = bot_snapshots;
        let snap_by_id: std::collections::HashMap<&str, &BotStatusSnapshot> = snapshots
            .iter()
            .map(|s| (s.account_id.as_str(), s))
            .collect();

        if self.accounts.accounts.is_empty() {
            theme::term_surface(ui, palette, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    ui.add_space(12.0);
                    ui.label(
                        RichText::new("No MUB accounts configured yet.")
                            .monospace()
                            .size(13.0)
                            .color(palette.ink_dim),
                    );
                    ui.add_space(6.0);
                    if theme::term_button(ui, palette, "OPEN 04 ACCOUNTS", ButtonTone::Player)
                        .clicked()
                    {
                        self.active_view = ActiveView::Accounts;
                    }
                    ui.add_space(12.0);
                });
            });
        } else {
            let filtered: Vec<&Account> = self
                .accounts
                .accounts
                .iter()
                .filter(|a| match self.manhattan_view.filter {
                    ManhattanAccountFilter::All => true,
                    ManhattanAccountFilter::Bots => a.role == AccountRole::Bot,
                    ManhattanAccountFilter::Msa => a.is_msa(),
                    ManhattanAccountFilter::Offline => !a.is_msa() && !a.is_fleet_bot(),
                })
                .collect();

            let list_h = (ui.available_height() * 0.56).max(170.0);
            egui::ScrollArea::vertical()
                .id_salt("manhattan_accounts_list")
                .max_height(list_h)
                .show(ui, |ui| {
                    for acc in filtered {
                        let snap = snap_by_id.get(acc.id.as_str()).copied();
                        let is_active = snap.is_some_and(|s| s.state.is_active());
                        let mut checked = self.manhattan_view.selected_accounts.contains(&acc.id);

                        theme::term_row(ui, palette, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                if ui.checkbox(&mut checked, "").changed() {
                                    if checked {
                                        self.manhattan_view
                                            .selected_accounts
                                            .insert(acc.id.clone());
                                    } else {
                                        self.manhattan_view.selected_accounts.remove(&acc.id);
                                    }
                                    settings_dirty = true;
                                }

                                let role_col = if acc.role == AccountRole::Bot {
                                    palette.bot
                                } else {
                                    palette.player
                                };
                                theme::term_badge(
                                    ui,
                                    if acc.role == AccountRole::Bot {
                                        "BOT"
                                    } else {
                                        "PLR"
                                    },
                                    palette.on_focus,
                                    role_col,
                                );

                                if acc.is_msa() {
                                    let tok_col = if acc.is_token_valid() {
                                        palette.mr
                                    } else {
                                        palette.warn
                                    };
                                    theme::term_badge(ui, "MSA", palette.on_focus, tok_col);
                                } else if acc.is_fleet_bot() {
                                    theme::term_badge(ui, "FLEET", palette.ink, palette.raised);
                                } else {
                                    theme::term_badge(ui, "OFFLINE", palette.ink, palette.raised);
                                }

                                ui.label(
                                    RichText::new(&acc.username)
                                        .monospace()
                                        .size(12.5)
                                        .strong()
                                        .color(palette.ink),
                                );

                                if is_active && ui.button("Show instance").clicked(){
                                    self.viewers.show(&acc.id,&acc.username,false,&self.manhattan_view.settings,&self.paths);
                                }
                                if let Some(enabled)=self.viewers.supports(&acc.username)
                                    && ui.add_enabled(enabled,egui::Button::new(if is_active{"Show external"}else{"Show instance"})).on_disabled_hover_text("This worker needs an updated Manhattan viewer interface.").clicked(){
                                        self.viewers.show(&acc.id,&acc.username,true,&self.manhattan_view.settings,&self.paths);
                                    }
                                if let Some(s) = snap {
                                    let st_col = match s.state {
                                        BotRunState::Working => palette.mr,
                                        BotRunState::Idle | BotRunState::Connected => palette.focus,
                                        BotRunState::Starting
                                        | BotRunState::Authenticating
                                        | BotRunState::Reconnecting => palette.warn,
                                        BotRunState::Stopped => palette.ink_muted,
                                        BotRunState::Error => palette.danger,
                                    };
                                    theme::term_badge(
                                        ui,
                                        s.state.label(),
                                        palette.on_focus,
                                        st_col,
                                    );

                                    if let Some([x, y, z]) = s.pos {
                                        ui.label(
                                            RichText::new(format!("{x:.0},{y:.0},{z:.0}"))
                                                .monospace()
                                                .size(11.0)
                                                .color(palette.ink_dim),
                                        );
                                    }
                                    if let Some(chunk) = &s.active_chunk {
                                        ui.label(
                                            RichText::new(format!(
                                                "{chunk} [{}]",
                                                s.completed_chunks
                                            ))
                                            .monospace()
                                            .size(11.0)
                                            .color(palette.bot),
                                        );
                                    } else if s.completed_chunks > 0 {
                                        ui.label(
                                            RichText::new(format!("[{} done]", s.completed_chunks))
                                                .monospace()
                                                .size(11.0)
                                                .color(palette.mr),
                                        );
                                    }
                                }

                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if is_active {
                                            if theme::term_button(
                                                ui,
                                                palette,
                                                "STOP",
                                                ButtonTone::Danger,
                                            )
                                            .clicked()
                                            {
                                                stop_ids.push(acc.id.clone());
                                            }
                                        } else if theme::term_button(
                                            ui,
                                            palette,
                                            "START",
                                            ButtonTone::Bot,
                                        )
                                        .clicked()
                                        {
                                            launch_list.push(acc.clone());
                                        }

                                        let viewing_logs =
                                            self.manhattan_view.log_account_id.as_deref()
                                                == Some(acc.id.as_str());
                                        if theme::term_button(
                                            ui,
                                            palette,
                                            "LOGS",
                                            if viewing_logs {
                                                ButtonTone::Focus
                                            } else {
                                                ButtonTone::Subtle
                                            },
                                        )
                                        .clicked()
                                        {
                                            self.manhattan_view.log_account_id = if viewing_logs {
                                                None
                                            } else {
                                                Some(acc.id.clone())
                                            };
                                        }
                                    },
                                );
                            });
                            if let Some(s) = snap {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!(
                                            "  {} · {}",
                                            s.server, s.last_message
                                        ))
                                        .monospace()
                                        .size(10.5)
                                        .color(palette.ink_muted),
                                    )
                                    .truncate(),
                                );
                            }
                        });
                    }
                });
        }

        ui.add_space(6.0);
        // Live Log Panel
        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            let focus_snap = self
                .manhattan_view
                .log_account_id
                .as_deref()
                .and_then(|id| snap_by_id.get(id).copied());
            ui.horizontal(|ui| {
                let title = match focus_snap {
                    Some(s) => format!("ENGINE LOGS · {}", s.username),
                    None => "ENGINE LOGS · ALL WORKERS / BUILD".to_string(),
                };
                theme::section_header(ui, palette, &title, palette.focus);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::term_button(ui, palette, "CLEAR", ButtonTone::Subtle).clicked() {
                        if self.manhattan_view.log_account_id.is_none() {
                            self.manhattan_view.source_logs.clear();
                        }
                        self.manhattan_mgr
                            .clear_logs(self.manhattan_view.log_account_id.as_deref());
                    }
                });
            });
            ui.add_space(4.0);
            egui::ScrollArea::vertical()
                .id_salt("manhattan_logs_scroll")
                .stick_to_bottom(true)
                .max_height(ui.available_height().max(90.0))
                .show(ui, |ui| {
                    if let Some(s) = focus_snap {
                        for line in &s.logs {
                            ui.label(
                                RichText::new(line)
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.ink_dim),
                            );
                        }
                    } else {
                        for line in &self.manhattan_view.source_logs {
                            ui.label(
                                RichText::new(line)
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.focus),
                            );
                        }
                        for s in &snapshots {
                            for line in &s.logs {
                                ui.label(
                                    RichText::new(format!("[{}] {line}", s.username))
                                        .monospace()
                                        .size(11.0)
                                        .color(palette.ink_dim),
                                );
                            }
                        }
                    }
                });
        });

        if let Some(del_id) = delete_build_id {
            match delete_manhattan_build(&self.paths, &del_id) {
                Ok(()) => {
                    self.manhattan_view.installed_builds =
                        list_installed_manhattan_builds(&self.paths);
                    self.manhattan_view.settings.engine_source = "builtin".to_string();
                    settings_dirty = true;
                    self.push_toast(ToastTone::Warn, format!("Deleted cached build {del_id}"));
                }
                Err(e) => {
                    self.push_toast(ToastTone::Danger, format!("Delete failed: {e}"));
                }
            }
        }
        if refresh_refs {
            self.manhattan_view.loading_refs = true;
            let repo = self.manhattan_view.settings.gh_repo.clone();
            let branch = self.manhattan_view.settings.gh_branch.clone();
            let tok = self.settings.effective_github_update_token();
            let tx = self.manhattan_view.src_tx.clone();
            let ctx_c = ctx.clone();
            self.rt.spawn(async move {
                let (branches, commits) = tokio::join!(
                    list_manhattan_branches(&repo, tok.as_deref()),
                    list_manhattan_commits(&repo, &branch, tok.as_deref(), 20),
                );
                let _ = tx.send(ManhattanSourceEvent::RefsLoaded {
                    branches: branches.map_err(|e| e.to_string()),
                    commits: commits.map_err(|e| e.to_string()),
                });
                ctx_c.request_repaint();
            });
        }
        if let Some((git_ref, msg)) = build_ref {
            self.manhattan_view.building = true;
            self.manhattan_view.log_account_id = None;
            self.manhattan_view.source_logs.clear();
            let repo = self.manhattan_view.settings.gh_repo.clone();
            let tok = self.settings.effective_github_update_token();
            let paths = self.paths.clone();
            let tx = self.manhattan_view.src_tx.clone();
            let ctx_c = ctx.clone();
            self.rt.spawn(async move {
                let tx_log = tx.clone();
                let ctx_log = ctx_c.clone();
                let res = build_manhattan_from_github(
                    &paths,
                    &repo,
                    &git_ref,
                    &msg,
                    tok.as_deref(),
                    move |line| {
                        let _ = tx_log.send(ManhattanSourceEvent::BuildLog(line));
                        ctx_log.request_repaint();
                    },
                )
                .await
                .map_err(|e| format!("{e:#}"));
                let _ = tx.send(ManhattanSourceEvent::BuildFinished(res));
                ctx_c.request_repaint();
            });
        }

        if settings_dirty {
            self.manhattan_view.save(&self.paths);
        }
        if stop_all_clicked {
            self.viewers.stop_external();
            let n = self.manhattan_mgr.stop_all();
            let mut ext_stopped = false;
            if let Some(kill_tx) = self.manhattan_view.ext_kill_tx.take() {
                let _ = kill_tx.send(true);
                ext_stopped = true;
            }
            self.push_toast(
                ToastTone::Warn,
                if ext_stopped {
                    format!("Stopped {n} built-in bot(s) and external worker.")
                } else {
                    format!("Stopped {n} Manhattan Rust bot(s).")
                },
            );
        }
        for id in stop_ids {
            self.manhattan_mgr.stop_bot(&id);
        }
        if !launch_list.is_empty() {
            self.launch_manhattan_bots(launch_list, ctx);
        }
    }

    fn launch_manhattan_bots(&mut self, accounts: Vec<Account>, ctx: &egui::Context) {
        let server_addr = self.manhattan_view.settings.server_addr.clone();
        let (host, port) = match parse_server_addr(&server_addr) {
            Ok(hp) => hp,
            Err(e) => {
                self.push_toast(ToastTone::Danger, format!("Invalid server address: {e}"));
                return;
            }
        };
        self.manhattan_view.save(&self.paths);

        // If an upstream cached GitHub build is selected, spawn it directly as a sidecar.
        if self.manhattan_view.settings.engine_source != "builtin" {
            let Some(build) =
                resolve_manhattan_build(&self.paths, &self.manhattan_view.settings.engine_source)
            else {
                self.push_toast(
                    ToastTone::Danger,
                    "Selected GitHub Manhattan build was not found on disk. Rebuild it or switch to Built-in.",
                );
                return;
            };
            if let Some(bot) = accounts.iter().find(|a| a.is_fleet_bot()) {
                self.push_toast(
                    ToastTone::Danger,
                    format!(
                        "{} is a Fleet bot: only the Built-in Engine can log it in.",
                        bot.username
                    ),
                );
                return;
            }
            if let Some(prev) = self.manhattan_view.ext_kill_tx.take() {
                let _ = prev.send(true);
            }
            let names: Vec<String> = accounts.iter().map(|a| a.username.clone()).collect();
            let (viewer_cap, mut view_commands) = self.viewers.external(names.clone());
            let (kill_tx, mut kill_rx) = tokio::sync::watch::channel(false);
            self.manhattan_view.ext_kill_tx = Some(kill_tx);
            self.manhattan_view.ext_running = true;
            self.manhattan_view.log_account_id = None;
            self.manhattan_view.push_source_log(format!(
                "Launching external Manhattan {} -> worker {port} {}",
                build.id,
                names.join(" ")
            ));
            let tx = self.manhattan_view.src_tx.clone();
            let ctx_ref = ctx.clone();
            let fast = self.manhattan_view.settings.fast_mode;
            self.rt.spawn(async move {
                let mut cmd = tokio::process::Command::new(&build.binary_path);
                cmd.arg("worker")
                    .arg(port.to_string())
                    .args(&names)
                    .env("MUB_VIEW_CONTROL", "1")
                    .env("MANHATTAN_FAST", if fast { "1" } else { "0" })
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped());
                #[cfg(windows)]
                cmd.creation_flags(0x0800_0000);
                let mut child = match cmd.spawn() {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = tx.send(ManhattanSourceEvent::ExtExited(format!(
                            "Failed to launch external Manhattan: {e}"
                        )));
                        ctx_ref.request_repaint();
                        return;
                    }
                };
                let mut control = child.stdin.take().unwrap();
                let control_task = tokio::spawn(async move {
                    use tokio::io::AsyncWriteExt;
                    while let Some(line) = view_commands.recv().await {
                        if control.write_all(line.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                });
                if let Some(out) = child.stdout.take() {
                    let tx_o = tx.clone();
                    let ctx_o = ctx_ref.clone();
                    tokio::spawn(async move {
                        let mut lines = BufReader::new(out).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            if line == viewer_protocol::CAP {
                                viewer_cap.store(true, std::sync::atomic::Ordering::Release);
                            }
                            let _ = tx_o.send(ManhattanSourceEvent::ExtLog(line));
                            ctx_o.request_repaint();
                        }
                    });
                }
                if let Some(err) = child.stderr.take() {
                    let tx_e = tx.clone();
                    let ctx_e = ctx_ref.clone();
                    tokio::spawn(async move {
                        let mut lines = BufReader::new(err).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            let _ = tx_e.send(ManhattanSourceEvent::ExtLog(line));
                            ctx_e.request_repaint();
                        }
                    });
                }
                let msg = tokio::select! {
                    status = child.wait() => match status {
                        Ok(s) => format!("External Manhattan exited ({s})"),
                        Err(e) => format!("External Manhattan wait error: {e}"),
                    },
                    _ = kill_rx.changed() => {
                        let _ = child.kill().await;
                        "External Manhattan stopped.".to_string()
                    }
                };
                control_task.abort();
                let _ = tx.send(ManhattanSourceEvent::ExtExited(msg));
                ctx_ref.request_repaint();
            });
            return;
        }

        let mode = self.manhattan_view.settings.mode;
        let tags = self.manhattan_view.settings.parsed_tags();
        let mgr = self.manhattan_mgr.clone();
        let msa_client_id = self.settings.msa_client_id.clone();
        let accounts_path = self.paths.accounts_file();
        let tx = self.tx.clone();
        let ctx_ref = ctx.clone();

        self.push_toast(
            ToastTone::Bot,
            format!(
                "Starting {} Rust bot(s) -> {host}:{port}...",
                accounts.len()
            ),
        );

        let rt_handle = self.rt.handle().clone();
        self.rt.spawn(async move {
            let stops = mgr.stop_all_count();
            for (i, acc) in accounts.into_iter().enumerate() {
                if i > 0 {
                    tokio::time::sleep(BOT_START_SPACING).await;
                }
                // "Stop all" also stops the bots that have not started yet.
                if mgr.stop_all_count() != stops {
                    break;
                }
                let fresh_acc = if acc.is_msa() && !acc.is_token_valid() {
                    let client = MsaAuthClient::new(&msa_client_id);
                    match client.refresh_account(&acc).await {
                        Ok(refreshed) => {
                            let _ = tx.send(BgEvent::AccountRefreshed(refreshed.clone()));
                            refreshed
                        }
                        Err(e) => {
                            let _ = tx.send(BgEvent::Toast(
                                ToastTone::Danger,
                                format!("Token refresh failed for {}: {e}", acc.username),
                            ));
                            continue;
                        }
                    }
                } else {
                    acc
                };

                let identity =
                    match account_to_bot_identity(&fresh_acc, &server_addr, &accounts_path) {
                        Ok(id) => id,
                        Err(e) => {
                            let _ = tx.send(BgEvent::Toast(ToastTone::Danger, e.to_string()));
                            continue;
                        }
                    };

                let cfg = BotRunConfig {
                    host: host.clone(),
                    port,
                    identity,
                    mode,
                    tags: tags.clone(),
                };
                let tx_refresh = tx.clone();
                let refresh = manhattan_identity_refresh(
                    fresh_acc.clone(),
                    msa_client_id.clone(),
                    server_addr.clone(),
                    accounts_path.clone(),
                    move |acc| {
                        let _ = tx_refresh.send(BgEvent::AccountRefreshed(acc));
                    },
                );
                if let Err(e) =
                    mgr.start_bot_with_refresh(&fresh_acc.id, cfg, Some(refresh), &rt_handle)
                {
                    let _ = tx.send(BgEvent::Toast(ToastTone::Danger, e.to_string()));
                }
                ctx_ref.request_repaint();
            }
        });
    }

    fn ui_manhattan_studio(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        let mut dirty = false;
        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            theme::section_header(ui, palette, "NEW EXCAVATION DRAFT (OFFLINE)", palette.focus);
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Project name:")
                        .monospace()
                        .size(11.5)
                        .color(palette.ink_dim),
                );
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut self.manhattan_view.settings.draft_name)
                            .desired_width(240.0)
                            .font(egui::FontId::monospace(12.0)),
                    )
                    .changed()
                {
                    dirty = true;
                }
            });
            ui.add_space(4.0);
            egui::Grid::new("mub_studio_coords").show(ui, |ui| {
                for h in ["Inclusive corners", "X", "Y", "Z"] {
                    ui.label(
                        RichText::new(h)
                            .monospace()
                            .size(11.5)
                            .strong()
                            .color(palette.ink_dim),
                    );
                }
                ui.end_row();
                for (row, corner) in self
                    .manhattan_view
                    .settings
                    .draft_corners
                    .iter_mut()
                    .enumerate()
                {
                    ui.label(
                        RichText::new(if row == 0 { "From" } else { "To" })
                            .monospace()
                            .size(11.5)
                            .color(palette.ink),
                    );
                    for (i, c) in corner.iter_mut().enumerate() {
                        let range = if i == 1 {
                            -64..=319
                        } else {
                            -29_999_984..=29_999_984
                        };
                        if ui.add(egui::DragValue::new(c).range(range)).changed() {
                            dirty = true;
                        }
                    }
                    ui.end_row();
                }
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Grid size:")
                        .monospace()
                        .size(11.5)
                        .color(palette.ink_dim),
                );
                if ui
                    .add(
                        egui::DragValue::new(&mut self.manhattan_view.settings.draft_grid_size)
                            .range(8..=128)
                            .suffix(" blocks"),
                    )
                    .changed()
                {
                    dirty = true;
                }
                ui.label(
                    RichText::new("Worker limit:")
                        .monospace()
                        .size(11.5)
                        .color(palette.ink_dim),
                );
                if ui
                    .add(
                        egui::DragValue::new(&mut self.manhattan_view.settings.draft_workers)
                            .range(1..=64),
                    )
                    .changed()
                {
                    dirty = true;
                }
            });
        });

        ui.add_space(6.0);
        let [a, b] = self.manhattan_view.settings.draft_corners;
        let bounds = [
            a[0].min(b[0]),
            a[1].min(b[1]),
            a[2].min(b[2]),
            a[0].max(b[0]),
            a[1].max(b[1]),
            a[2].max(b[2]),
        ];
        let box3 = Box3::from_bounds(bounds);
        let volume = i64::from(box3.east - box3.x + 1)
            * i64::from(box3.top - box3.y + 1)
            * i64::from(box3.south - box3.z + 1);

        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            match split_box_sections(
                "clear",
                box3,
                self.manhattan_view.settings.draft_grid_size,
                Some(4096),
            ) {
                Err(e) => {
                    ui.label(
                        RichText::new(e.to_string())
                            .monospace()
                            .color(palette.danger),
                    );
                }
                Ok(sections) => {
                    ui.label(
                        RichText::new(format!("{volume} blocks / {} sections", sections.len()))
                            .monospace()
                            .size(14.0)
                            .strong()
                            .color(palette.mr),
                    );
                    ui.add_space(4.0);
                    egui::ScrollArea::vertical()
                        .id_salt("mub_studio_sections")
                        .max_height(180.0)
                        .show(ui, |ui| {
                            for s in &sections {
                                ui.monospace(format!(
                                    "{:<26} center {}, {}",
                                    s.chunk_key, s.center_x, s.center_z
                                ));
                            }
                        });
                    ui.add_space(6.0);
                    let valid_name = !self.manhattan_view.settings.draft_name.trim().is_empty();
                    ui.add_enabled_ui(valid_name, |ui| {
                        ui.horizontal(|ui| {
                            if theme::term_button(
                                ui,
                                palette,
                                "SAVE PROJECT JSON",
                                ButtonTone::Focus,
                            )
                            .clicked()
                            {
                                self.export_studio_draft(&sections, bounds, false);
                            }
                            if theme::term_button(
                                ui,
                                palette,
                                "EXPORT FLEET REQUEST",
                                ButtonTone::Bot,
                            )
                            .clicked()
                            {
                                self.export_studio_draft(&sections, bounds, true);
                            }
                        });
                    });
                }
            }
            if !self.manhattan_view.studio_status.is_empty() {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(&self.manhattan_view.studio_status)
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_dim),
                );
            }
        });

        if dirty {
            self.manhattan_view.save(&self.paths);
        }
    }

    fn export_studio_draft(&mut self, sections: &[SectionSpec], bounds: [i32; 6], fleet: bool) {
        let project: Value = json!({
            "version": 1,
            "id": mub_core::manhattan_engine::fleet::RELEASE,
            "name": self.manhattan_view.settings.draft_name.trim(),
            "world": "manhattan",
            "chunkSize": self.manhattan_view.settings.draft_grid_size,
            "chunkSizeY": 0,
            "places": {"areas": {"excavation": [bounds]}},
            "tasks": [{"id": "clear", "kind": "CLEAR_AREA", "enabled": true, "label": "Excavation", "areaName": "excavation"}]
        });
        let value = if fleet {
            submit_job_msg(
                &project,
                "minecraft:overworld",
                self.manhattan_view.settings.draft_workers,
                sections,
            )
        } else {
            project
        };
        let filename = if fleet {
            "excavation.fleet.json"
        } else {
            "excavation.json"
        };
        if let Some(path) = rfd::FileDialog::new().set_file_name(filename).save_file() {
            self.manhattan_view.studio_status = match std::fs::write(
                &path,
                serde_json::to_vec_pretty(&value).unwrap_or_default(),
            ) {
                Ok(()) => format!("Saved {}", path.display()),
                Err(e) => format!("Save failed — {e}"),
            };
        }
    }
}
