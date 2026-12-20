//! Bot Wall: live thumbnails, live health & bot telemetry (`mub-telemetry.json`, replay sidecars,
//! and logs), and an interactive Live 2D Fleet Map.

pub mod capture;
pub mod telemetry;
pub mod tiles;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText};
use mub_core::{AppPaths, BotTelemetry, InstanceState, InstanceStatus, LogSummary, ProfileKind};

use self::capture::{
    CAPTURE_EVERY, DiskTelemetry, SharedCapture, Thumb, WindowTelemetry, capture_loop,
};
use self::telemetry::WallTelemetryCache;
use self::tiles::{TileViewItem, has_issue, render_tile, sort_rank};
use crate::app::AppCtx;
use crate::widgets::fleet_map::{FleetMapMarker, FleetMapState};
use crate::widgets::theme::{self, ButtonTone};

pub enum WallAction {
    Show(String),
    Hide(String),
    HideAllBots,
    ShowAll,
    UnhideOrphans,
    OpenConsole(String),
    Stop(String),
    Restart(String),
    RestartIssues(Vec<String>),
    CopyDiagnostics(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum WallFilter {
    #[default]
    All,
    Bots,
    Issues,
}

pub struct WallState {
    shared: Arc<Mutex<SharedCapture>>,
    stop: Arc<AtomicBool>,
    thumbs: HashMap<String, Thumb>,
    win_telemetry: HashMap<String, WindowTelemetry>,
    disk_telemetry: HashMap<String, DiskTelemetry>,
    disk_telemetry_rev: u64,
    telemetry_cache: WallTelemetryCache,
    filter: WallFilter,
    search: String,
    dismissed: HashSet<String>,
    show_fleet_map: bool,
    fleet_map: FleetMapState,
    highlighted_profile_id: Option<String>,
}

impl Drop for WallState {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl WallState {
    pub fn new(ctx: &egui::Context, paths: AppPaths) -> Self {
        let shared = Arc::new(Mutex::new(SharedCapture::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let worker = Arc::clone(&shared);
        let worker_stop = Arc::clone(&stop);
        let ctx_c = ctx.clone();
        std::thread::Builder::new()
            .name("mub-wall-capture".into())
            .spawn(move || capture_loop(worker, paths, ctx_c, worker_stop))
            .expect("spawn wall capture thread");
        Self {
            shared,
            stop,
            thumbs: HashMap::new(),
            win_telemetry: HashMap::new(),
            disk_telemetry: HashMap::new(),
            disk_telemetry_rev: 0,
            telemetry_cache: WallTelemetryCache::default(),
            filter: WallFilter::All,
            search: String::new(),
            dismissed: HashSet::new(),
            show_fleet_map: false,
            fleet_map: FleetMapState::default(),
            highlighted_profile_id: None,
        }
    }

    pub fn task_progress(&mut self, status: &mub_core::InstanceStatus) -> Option<(&str, f32)> {
        self.telemetry_cache.update(
            status,
            self.disk_telemetry.get(&status.profile_id),
            self.disk_telemetry_rev,
        );
        let (_, telemetry) = self.telemetry_cache.get(&status.profile_id)?;
        let telemetry = telemetry?;
        Some((
            telemetry.objective.as_deref().unwrap_or("Bot task"),
            telemetry.progress?,
        ))
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, ctx: &AppCtx<'_>) -> Vec<WallAction> {
        let mut actions = Vec::new();
        let palette = ctx.palette;
        let statuses = ctx.statuses;
        let profiles = ctx.profiles;

        for s in statuses.values() {
            if s.state.is_active() {
                self.dismissed.remove(&s.profile_id);
            }
        }

        let is_bot = |s: &InstanceStatus| {
            profiles
                .get(&s.profile_id)
                .map(|p| p.kind == ProfileKind::Bot)
                .unwrap_or(true)
        };

        let live: Vec<&InstanceStatus> =
            statuses.values().filter(|s| s.state.is_active()).collect();
        self.sync_with_capture(ui.ctx(), &live);

        let visible_ids: HashSet<&str> = statuses
            .values()
            .filter(|s| s.state.is_active() || !self.dismissed.contains(&s.profile_id))
            .map(|s| s.profile_id.as_str())
            .collect();
        self.telemetry_cache.retain_ids(&visible_ids);

        // Update telemetry cache first (zero disk I/O), then borrow immutable slices for rendering.
        for s in statuses.values() {
            if visible_ids.contains(s.profile_id.as_str()) {
                let disk = self.disk_telemetry.get(&s.profile_id);
                self.telemetry_cache
                    .update(s, disk, self.disk_telemetry_rev);
            }
        }

        struct Row<'a> {
            status: &'a InstanceStatus,
            summary: &'a LogSummary,
            bot_tel: Option<&'a BotTelemetry>,
        }

        let mut all_visible: Vec<Row<'_>> = statuses
            .values()
            .filter(|s| visible_ids.contains(s.profile_id.as_str()))
            .filter_map(|s| {
                self.telemetry_cache
                    .get(&s.profile_id)
                    .map(|(summary, bot_tel)| Row {
                        status: s,
                        summary,
                        bot_tel,
                    })
            })
            .collect();

        all_visible.sort_by(|a, b| {
            sort_rank(a.status, is_bot(a.status))
                .cmp(&sort_rank(b.status, is_bot(b.status)))
                .then_with(|| {
                    a.status
                        .profile_name
                        .to_lowercase()
                        .cmp(&b.status.profile_name.to_lowercase())
                })
        });

        let hidden_n = live
            .iter()
            .filter(|s| {
                self.win_telemetry
                    .get(&s.profile_id)
                    .and_then(|t| t.hidden)
                    .unwrap_or(false)
            })
            .count();

        let issue_ids: Vec<String> = all_visible
            .iter()
            .filter(|r| {
                has_issue(
                    r.status,
                    self.win_telemetry.get(&r.status.profile_id),
                    r.summary,
                )
            })
            .map(|r| r.status.profile_id.clone())
            .collect();
        let issues_n = issue_ids.len();

        // Header
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("BOT WALL")
                    .monospace()
                    .size(16.0)
                    .strong()
                    .color(palette.ink),
            );
            ui.label(
                RichText::new(format!("{} running · {} hidden", live.len(), hidden_n))
                    .monospace()
                    .size(12.0)
                    .color(palette.ink_dim),
            );
            if issues_n > 0 {
                theme::term_badge(
                    ui,
                    &format!("{issues_n} ISSUE{}", if issues_n == 1 { "" } else { "S" }),
                    palette.danger,
                    palette.danger_bg,
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::term_button(ui, palette, "UNHIDE LOST", ButtonTone::Subtle)
                    .on_hover_text(
                        "Show every hidden Java game window on this PC, also ones mub no longer tracks",
                    )
                    .clicked()
                {
                    actions.push(WallAction::UnhideOrphans);
                }
                if theme::term_button(ui, palette, "SHOW ALL", ButtonTone::Secondary).clicked() {
                    actions.push(WallAction::ShowAll);
                }
                if theme::term_button(ui, palette, "HIDE ALL BOTS", ButtonTone::Bot).clicked() {
                    actions.push(WallAction::HideAllBots);
                }
                if issues_n > 0
                    && theme::term_button(ui, palette, "RESTART ISSUES", ButtonTone::Warn)
                        .on_hover_text("Stop and restart every crashed, disconnected, or erroring instance")
                        .clicked()
                {
                    actions.push(WallAction::RestartIssues(issue_ids.clone()));
                }
                let map_tone = if self.show_fleet_map {
                    ButtonTone::Focus
                } else {
                    ButtonTone::Secondary
                };
                if theme::term_button(ui, palette, "2D MAP", map_tone)
                    .on_hover_text("Toggle live 2D fleet map (mub-telemetry.json / replay / logs)")
                    .clicked()
                {
                    self.show_fleet_map = !self.show_fleet_map;
                }
            });
        });
        ui.add_space(4.0);

        // Filter & search bar
        ui.horizontal(|ui| {
            for (f, label, tone) in [
                (WallFilter::All, "ALL", ButtonTone::Focus),
                (WallFilter::Bots, "BOTS", ButtonTone::Bot),
                (WallFilter::Issues, "ISSUES", ButtonTone::Danger),
            ] {
                let active = self.filter == f;
                if theme::term_button(
                    ui,
                    palette,
                    label,
                    if active { tone } else { ButtonTone::Subtle },
                )
                .clicked()
                {
                    self.filter = f;
                }
            }

            ui.add_space(6.0);
            theme::term_search_bar(
                ui,
                palette,
                &mut self.search,
                "/",
                "filter name, account, server, tag, objective...",
                240.0,
            );

            let stopped_n = all_visible
                .iter()
                .filter(|r| {
                    matches!(
                        r.status.state,
                        InstanceState::Stopped { .. } | InstanceState::Failed { .. }
                    )
                })
                .count();
            if stopped_n > 0 {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::term_button(ui, palette, "CLEAR STOPPED", ButtonTone::Subtle)
                        .on_hover_text("Dismiss all stopped and failed tiles from the Wall")
                        .clicked()
                    {
                        for r in &all_visible {
                            if matches!(
                                r.status.state,
                                InstanceState::Stopped { .. } | InstanceState::Failed { .. }
                            ) {
                                self.dismissed.insert(r.status.profile_id.clone());
                            }
                        }
                    }
                });
            }
        });

        theme::term_divider(ui, palette);
        ui.add_space(6.0);

        if self.show_fleet_map {
            let markers: Vec<FleetMapMarker> = all_visible
                .iter()
                .filter_map(|r| {
                    let bt = r.bot_tel?;
                    let pos = bt.position?;
                    Some(FleetMapMarker {
                        profile_id: r.status.profile_id.clone(),
                        name: r.status.profile_name.clone(),
                        account: r.status.account_name.clone(),
                        pos,
                        dimension: bt.dimension.clone(),
                        objective: bt.objective.clone(),
                        progress: bt.progress,
                        has_issue: has_issue(
                            r.status,
                            self.win_telemetry.get(&r.status.profile_id),
                            r.summary,
                        ),
                        is_bot: is_bot(r.status),
                    })
                })
                .collect();

            if let Some(clicked_id) = self.fleet_map.ui(ui, palette, &markers) {
                self.highlighted_profile_id = Some(clicked_id.clone());
                actions.push(WallAction::Show(clicked_id));
            }
            ui.add_space(8.0);
        }

        let needle = self.search.trim().to_ascii_lowercase();
        let filtered: Vec<Row<'_>> = all_visible
            .into_iter()
            .filter(|r| match self.filter {
                WallFilter::All => true,
                WallFilter::Bots => is_bot(r.status),
                WallFilter::Issues => has_issue(
                    r.status,
                    self.win_telemetry.get(&r.status.profile_id),
                    r.summary,
                ),
            })
            .filter(|r| {
                if needle.is_empty() {
                    return true;
                }
                let s = r.status;
                let profile = profiles.get(&s.profile_id);
                s.profile_name.to_ascii_lowercase().contains(&needle)
                    || s.account_name.to_ascii_lowercase().contains(&needle)
                    || r.summary
                        .connected_server
                        .as_deref()
                        .is_some_and(|srv| srv.to_ascii_lowercase().contains(&needle))
                    || r.bot_tel
                        .as_ref()
                        .and_then(|bt| bt.objective.as_deref())
                        .is_some_and(|obj| obj.to_ascii_lowercase().contains(&needle))
                    || profile
                        .and_then(|p| p.quick_connect.as_deref())
                        .is_some_and(|srv| srv.to_ascii_lowercase().contains(&needle))
                    || profile
                        .and_then(|p| p.group.as_deref())
                        .is_some_and(|g| g.to_ascii_lowercase().contains(&needle))
                    || profile.is_some_and(|p| {
                        p.tags
                            .iter()
                            .any(|t| t.to_ascii_lowercase().contains(&needle))
                    })
            })
            .collect();

        if filtered.is_empty() {
            ui.add_space(40.0);
            ui.vertical_centered(|ui| {
                let title =
                    if live.is_empty() && needle.is_empty() && self.filter == WallFilter::All {
                        "No instances running."
                    } else {
                        "No bots match the current filter."
                    };
                ui.label(
                    RichText::new(title)
                        .monospace()
                        .size(14.0)
                        .color(palette.ink_dim),
                );
                ui.label(
                    RichText::new(
                        "Bot windows start hidden and show up here with live previews, RAM/CPU, server status, objectives, and logs.\nClick a picture to bring that game to the front.",
                    )
                    .monospace()
                    .size(12.0)
                    .color(palette.ink_muted),
                );
            });
            return actions;
        }

        let gap = 10.0;
        let tile_w = self::capture::THUMB_W as f32 + 2.0 * 8.0 + 2.0;
        let cols = (((ui.available_width() + gap) / (tile_w + gap)).floor() as usize).max(1);

        let mut to_dismiss: Vec<String> = Vec::new();
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for row in filtered.chunks(cols) {
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for r in row {
                            let pid = &r.status.profile_id;
                            render_tile(
                                ui,
                                palette,
                                TileViewItem {
                                    status: r.status,
                                    profile: profiles.get(pid),
                                    is_bot: is_bot(r.status),
                                    log: r.summary,
                                    bot_tel: r.bot_tel,
                                    win_tel: self.win_telemetry.get(pid),
                                    thumb: self.thumbs.get(pid),
                                    highlighted: self.highlighted_profile_id.as_deref()
                                        == Some(pid.as_str()),
                                },
                                &mut actions,
                                &mut to_dismiss,
                            );
                        }
                    });
                    ui.add_space(gap);
                }
            });

        for id in to_dismiss {
            self.dismissed.insert(id);
        }

        actions
    }

    fn sync_with_capture(&mut self, ctx: &egui::Context, live: &[&InstanceStatus]) {
        let mut sh = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        sh.visible_until = Some(Instant::now() + Duration::from_millis(1500));
        sh.telemetry_ids = live.iter().map(|s| s.profile_id.clone()).collect();
        sh.targets = live
            .iter()
            .filter(|s| s.state == InstanceState::Running)
            .filter_map(|s| s.pid.map(|p| (s.profile_id.clone(), p)))
            .collect();
        let wanted: HashSet<String> = sh.targets.iter().map(|(id, _)| id.clone()).collect();
        sh.frames.retain(|id, _| wanted.contains(id.as_str()));
        self.thumbs.retain(|id, _| wanted.contains(id.as_str()));
        self.win_telemetry
            .retain(|id, _| wanted.contains(id.as_str()));

        if sh.disk_telemetry_rev != self.disk_telemetry_rev {
            self.disk_telemetry_rev = sh.disk_telemetry_rev;
            self.disk_telemetry = sh.disk_telemetry.clone();
        }
        let live_ids: HashSet<&str> = live.iter().map(|s| s.profile_id.as_str()).collect();
        self.disk_telemetry
            .retain(|id, _| live_ids.contains(id.as_str()));

        for (id, cap) in sh.frames.iter_mut() {
            self.win_telemetry.insert(id.clone(), cap.telemetry.clone());
            let Some(frame) = cap.frame.take() else {
                continue;
            };
            let img = egui::ColorImage::from_rgba_unmultiplied(
                [frame.width as usize, frame.height as usize],
                &frame.rgba,
            );
            match self.thumbs.get_mut(id) {
                Some(t) => {
                    t.tex.set(img, egui::TextureOptions::LINEAR);
                    t.at = cap.at;
                }
                None => {
                    let tex =
                        ctx.load_texture(format!("wall-{id}"), img, egui::TextureOptions::LINEAR);
                    self.thumbs.insert(id.clone(), Thumb { tex, at: cap.at });
                }
            }
        }
        drop(sh);
        ctx.request_repaint_after(CAPTURE_EVERY);
    }
}
