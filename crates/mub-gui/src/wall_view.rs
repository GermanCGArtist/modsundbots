//! Bot Wall: live thumbnails and live health/activity telemetry for running (and recently
//! stopped/crashed) instances, so hidden bots can be monitored at a glance without cluttering
//! the desktop. Click a picture (or SHOW) to bring the real window to the front.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Sense, Stroke};
use mub_core::window::{self, Frame};
use mub_core::{InstanceState, InstanceStatus, Profile, ProfileKind, ProfileStore};

use crate::instance_view::format_playtime;
use crate::theme::{self, ButtonTone, Palette};

/// Thumbnail width in pixels; frames are scaled down to this before they reach the GUI thread.
const THUMB_W: u32 = 320;
const CAPTURE_EVERY: Duration = Duration::from_millis(1000);

pub enum WallAction {
    Show(String),
    Hide(String),
    HideAllBots,
    ShowAll,
    UnhideOrphans,
    OpenConsole(String),
    Stop(String),
    Restart(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum WallFilter {
    #[default]
    All,
    Bots,
    Issues,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BotActivity {
    Starting,
    Connecting(Option<String>),
    InGame,
    Disconnected(Option<String>),
    Stopping,
}

#[derive(Debug, Clone, Default)]
struct LogSummary {
    errors: usize,
    warnings: usize,
    activity: Option<BotActivity>,
    connected_server: Option<String>,
    last_line: Option<String>,
    last_issue: Option<String>,
    recent_lines: Vec<String>,
}

#[derive(Debug, Clone, Default)]
struct Telemetry {
    hidden: Option<bool>,
    hung: bool,
    window_title: Option<String>,
    memory_mb: Option<u64>,
    cpu_pct: Option<f32>,
}

#[derive(Default)]
struct Shared {
    /// (profile id, pid) of the instances to capture.
    targets: Vec<(String, u32)>,
    /// Latest frame & telemetry per profile.
    frames: HashMap<String, Captured>,
    /// The capture thread only works while the Wall is on screen.
    visible_until: Option<Instant>,
}

struct Captured {
    frame: Option<Frame>,
    telemetry: Telemetry,
    at: Instant,
}

struct Thumb {
    tex: egui::TextureHandle,
    at: Instant,
}

pub struct WallState {
    shared: Arc<Mutex<Shared>>,
    thumbs: HashMap<String, Thumb>,
    telemetry: HashMap<String, Telemetry>,
    filter: WallFilter,
    search: String,
    /// Stopped/failed profile IDs dismissed from the Wall until they run again.
    dismissed: HashSet<String>,
}

impl WallState {
    pub fn new(ctx: &egui::Context) -> Self {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let worker = Arc::clone(&shared);
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("mub-wall-capture".into())
            .spawn(move || capture_loop(worker, ctx))
            .expect("spawn wall capture thread");
        Self {
            shared,
            thumbs: HashMap::new(),
            telemetry: HashMap::new(),
            filter: WallFilter::All,
            search: String::new(),
            dismissed: HashSet::new(),
        }
    }

    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        palette: &Palette,
        statuses: &HashMap<String, InstanceStatus>,
        profiles: &ProfileStore,
    ) -> Vec<WallAction> {
        let mut actions = Vec::new();

        // Any instance that started running again clears its dismissed state.
        for s in statuses.values() {
            if matches!(
                s.state,
                InstanceState::Running
                    | InstanceState::Preparing
                    | InstanceState::Restarting { .. }
            ) {
                self.dismissed.remove(&s.profile_id);
            }
        }

        let is_bot = |s: &InstanceStatus| {
            profiles
                .get(&s.profile_id)
                .map(|p| p.kind == ProfileKind::Bot)
                .unwrap_or(true)
        };

        // Live instances for capture sync.
        let live: Vec<&InstanceStatus> = statuses
            .values()
            .filter(|s| {
                matches!(
                    s.state,
                    InstanceState::Running
                        | InstanceState::Preparing
                        | InstanceState::Restarting { .. }
                )
            })
            .collect();

        self.sync_with_capture(ui.ctx(), &live);

        // Visible tiles on the Wall: all live instances + non-dismissed stopped/failed instances.
        let mut all_visible: Vec<(&InstanceStatus, LogSummary)> = statuses
            .values()
            .filter(|s| {
                matches!(
                    s.state,
                    InstanceState::Running
                        | InstanceState::Preparing
                        | InstanceState::Restarting { .. }
                ) || !self.dismissed.contains(&s.profile_id)
            })
            .map(|s| (s, analyze_logs(&s.logs)))
            .collect();

        // Sort: live bots -> live players -> failed/crashed -> cleanly stopped; then by name.
        all_visible.sort_by(|(a, _), (b, _)| {
            sort_rank(a, is_bot(a))
                .cmp(&sort_rank(b, is_bot(b)))
                .then_with(|| a.profile_name.to_lowercase().cmp(&b.profile_name.to_lowercase()))
        });

        let hidden_n = live
            .iter()
            .filter(|s| {
                self.telemetry
                    .get(&s.profile_id)
                    .and_then(|t| t.hidden)
                    .unwrap_or(false)
            })
            .count();

        let issues_n = all_visible
            .iter()
            .filter(|(s, log)| has_issue(s, self.telemetry.get(&s.profile_id), log))
            .count();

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
                "filter name, account, server, tag...",
                230.0,
            );

            let stopped_n = all_visible
                .iter()
                .filter(|(s, _)| matches!(s.state, InstanceState::Stopped { .. } | InstanceState::Failed { .. }))
                .count();
            if stopped_n > 0 {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::term_button(ui, palette, "CLEAR STOPPED", ButtonTone::Subtle)
                        .on_hover_text("Dismiss all stopped and failed tiles from the Wall")
                        .clicked()
                    {
                        for (s, _) in &all_visible {
                            if matches!(
                                s.state,
                                InstanceState::Stopped { .. } | InstanceState::Failed { .. }
                            ) {
                                self.dismissed.insert(s.profile_id.clone());
                            }
                        }
                    }
                });
            }
        });

        theme::term_divider(ui, palette);
        ui.add_space(6.0);

        let needle = self.search.trim().to_ascii_lowercase();
        let filtered: Vec<(&InstanceStatus, LogSummary)> = all_visible
            .into_iter()
            .filter(|(s, log)| match self.filter {
                WallFilter::All => true,
                WallFilter::Bots => is_bot(s),
                WallFilter::Issues => has_issue(s, self.telemetry.get(&s.profile_id), log),
            })
            .filter(|(s, log)| {
                if needle.is_empty() {
                    return true;
                }
                let profile = profiles.get(&s.profile_id);
                s.profile_name.to_ascii_lowercase().contains(&needle)
                    || s.account_name.to_ascii_lowercase().contains(&needle)
                    || log
                        .connected_server
                        .as_deref()
                        .map(|srv| srv.to_ascii_lowercase().contains(&needle))
                        .unwrap_or(false)
                    || profile
                        .and_then(|p| p.quick_connect.as_deref())
                        .map(|srv| srv.to_ascii_lowercase().contains(&needle))
                        .unwrap_or(false)
                    || profile
                        .and_then(|p| p.group.as_deref())
                        .map(|g| g.to_ascii_lowercase().contains(&needle))
                        .unwrap_or(false)
                    || profile
                        .map(|p| p.tags.iter().any(|t| t.to_ascii_lowercase().contains(&needle)))
                        .unwrap_or(false)
            })
            .collect();

        if filtered.is_empty() {
            ui.add_space(40.0);
            ui.vertical_centered(|ui| {
                let title = if live.is_empty() && needle.is_empty() && self.filter == WallFilter::All {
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
                        "Bot windows start hidden and show up here with live previews, RAM/CPU, server status, and logs.\nClick a picture to bring that game to the front.",
                    )
                    .monospace()
                    .size(12.0)
                    .color(palette.ink_muted),
                );
            });
            return actions;
        }

        let thumb = egui::vec2(THUMB_W as f32, THUMB_W as f32 * 9.0 / 16.0);
        let gap = 10.0;
        let tile_w = thumb.x + 2.0 * 8.0 + 2.0;
        let cols = (((ui.available_width() + gap) / (tile_w + gap)).floor() as usize).max(1);

        let mut to_dismiss: Vec<String> = Vec::new();
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for row in filtered.chunks(cols) {
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for (s, log) in row {
                            let profile = profiles.get(&s.profile_id);
                            self.tile(
                                ui,
                                palette,
                                s,
                                profile,
                                is_bot(s),
                                log,
                                thumb,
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

    #[allow(clippy::too_many_arguments)]
    fn tile(
        &self,
        ui: &mut egui::Ui,
        palette: &Palette,
        s: &InstanceStatus,
        profile: Option<&Profile>,
        bot: bool,
        log: &LogSummary,
        thumb: egui::Vec2,
        actions: &mut Vec<WallAction>,
        to_dismiss: &mut Vec<String>,
    ) {
        let tel = self.telemetry.get(&s.profile_id);
        let hidden = tel.and_then(|t| t.hidden);
        let hung = tel.map(|t| t.hung).unwrap_or(false);
        let is_live = matches!(
            s.state,
            InstanceState::Running | InstanceState::Preparing | InstanceState::Restarting { .. }
        );
        let is_crashed = is_crashed_state(&s.state);
        let is_disconnected = matches!(log.activity, Some(BotActivity::Disconnected(_)));

        let border = if is_crashed || hung || is_disconnected {
            palette.danger
        } else if log.errors > 0
            || matches!(
                s.state,
                InstanceState::Preparing | InstanceState::Restarting { .. }
            )
        {
            palette.warn
        } else if is_live && hidden == Some(false) {
            palette.focus
        } else {
            palette.border
        };

        theme::term_box(ui, palette.surface, border, Margin::same(8), |ui| {
            ui.set_width(thumb.x);

            // Row 1: Name, kind badge, and window/process state badge
            ui.horizontal(|ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(&s.profile_name)
                            .monospace()
                            .size(13.0)
                            .strong()
                            .color(palette.ink),
                    )
                    .truncate(),
                );
                if bot {
                    theme::term_badge(ui, "BOT", palette.bot, palette.bot_bg);
                } else {
                    theme::term_badge(ui, "PLAYER", palette.player, palette.player_bg);
                }
                if profile.is_some_and(|p| p.auto_restart) {
                    theme::term_badge(ui, "AUTO", palette.warn, palette.warn_bg);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    match (&s.state, hung, hidden) {
                        (InstanceState::Failed { .. }, _, _) => {
                            theme::term_badge(ui, "FAILED", palette.danger, palette.danger_bg)
                        }
                        (InstanceState::Stopped { exit_code: Some(c) }, _, _) if *c != 0 => {
                            theme::term_badge(ui, &format!("EXIT {c}"), palette.danger, palette.danger_bg)
                        }
                        (InstanceState::Stopped { .. }, _, _) => {
                            theme::term_badge(ui, "STOPPED", palette.ink_muted, palette.raised)
                        }
                        (InstanceState::Preparing, _, _) => {
                            theme::term_badge(ui, "STARTING", palette.warn, palette.warn_bg)
                        }
                        (InstanceState::Restarting { attempt, .. }, _, _) => {
                            theme::term_badge(ui, &format!("RETRY #{attempt}"), palette.warn, palette.warn_bg)
                        }
                        (_, true, _) => {
                            theme::term_badge(ui, "HUNG", palette.danger, palette.danger_bg)
                        }
                        (_, false, Some(true)) => {
                            theme::term_badge(ui, "HIDDEN", palette.meta, palette.meta_bg)
                        }
                        (_, false, Some(false)) => {
                            theme::term_badge(ui, "SHOWN", palette.focus, palette.focus_bg)
                        }
                        (_, false, None) => {
                            theme::term_badge(ui, "NO WINDOW", palette.ink_muted, palette.raised)
                        }
                    }
                });
            });

            // Row 2: Profile & server context (MC version, loader, server, group/tags)
            let server = log
                .connected_server
                .as_deref()
                .or_else(|| profile.and_then(|p| p.quick_connect.as_deref()))
                .map(str::trim)
                .filter(|v| !v.is_empty());
            let mut meta_parts: Vec<String> = Vec::new();
            if let Some(p) = profile {
                meta_parts.push(format!("{} · {}", p.mc_version, p.mod_loader));
            }
            if let Some(srv) = server {
                meta_parts.push(format!("@ {srv}"));
            }
            if let Some(g) = profile.and_then(|p| p.group.as_deref()).filter(|g| !g.trim().is_empty()) {
                meta_parts.push(format!("[{g}]"));
            }
            if !meta_parts.is_empty() {
                let meta_resp = ui.add(
                    egui::Label::new(
                        RichText::new(meta_parts.join(" · "))
                            .monospace()
                            .size(10.5)
                            .color(palette.ink_muted),
                    )
                    .truncate(),
                );
                if let Some(p) = profile {
                    meta_resp.on_hover_ui(|ui| {
                        ui.label(
                            RichText::new(format!("Profile: {} ({})", p.name, p.kind))
                                .monospace()
                                .strong(),
                        );
                        ui.label(
                            RichText::new(format!("Version: {} ({})", p.mc_version, p.mod_loader))
                                .monospace()
                                .size(11.0),
                        );
                        ui.label(
                            RichText::new(format!("Account: {}", s.account_name))
                                .monospace()
                                .size(11.0),
                        );
                        if let Some(srv) = server {
                            ui.label(
                                RichText::new(format!("Server: {srv}"))
                                    .monospace()
                                    .size(11.0),
                            );
                        }
                        ui.label(
                            RichText::new(format!("Heap: {}-{} MB", p.memory_min_mb, p.memory_max_mb))
                                .monospace()
                                .size(11.0),
                        );
                        if let Some((w, h)) = p.resolution {
                            ui.label(
                                RichText::new(format!("Resolution: {w}×{h}"))
                                    .monospace()
                                    .size(11.0),
                            );
                        }
                        if !p.tags.is_empty() {
                            ui.label(
                                RichText::new(format!("Tags: {}", p.tags.join(", ")))
                                    .monospace()
                                    .size(11.0),
                            );
                        }
                        if let Some(title) = tel.and_then(|t| t.window_title.as_deref()) {
                            ui.label(
                                RichText::new(format!("Window: {title}"))
                                    .monospace()
                                    .size(11.0),
                            );
                        }
                    });
                }
            }
            ui.add_space(4.0);

            // Picture (click = show + focus if live, or open console if stopped/failed)
            let (rect, resp) = ui.allocate_exact_size(thumb, Sense::click());
            let painter = ui.painter_at(rect);
            painter.rect_filled(rect, CornerRadius::ZERO, Color32::from_gray(12));
            if is_live && let Some(t) = self.thumbs.get(&s.profile_id) {
                let size = t.tex.size_vec2();
                let scale = (rect.width() / size.x).min(rect.height() / size.y);
                let img = egui::Rect::from_center_size(rect.center(), size * scale);
                painter.image(
                    t.tex.id(),
                    img,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
                let age = t.at.elapsed().as_secs();
                if age >= 5 {
                    draw_overlay_pill(
                        &painter,
                        rect.right_bottom() - egui::vec2(6.0, 6.0),
                        egui::Align2::RIGHT_BOTTOM,
                        &format!("{age}s old"),
                        palette.warn,
                    );
                }
            } else {
                let (msg, msg_color) = match &s.state {
                    InstanceState::Preparing => (
                        s.progress.clone().unwrap_or_else(|| "preparing…".into()),
                        palette.warn,
                    ),
                    InstanceState::Restarting { attempt, reason } => (
                        format!("Auto-restarting (#{attempt})…\n{}", truncate_chars(reason, 64)),
                        palette.warn,
                    ),
                    InstanceState::Failed { error } => (
                        format!("Launch failed:\n{}", truncate_chars(error, 72)),
                        palette.danger,
                    ),
                    InstanceState::Stopped { exit_code: Some(c) } if *c != 0 => (
                        format!("Process exited with code {c}\nClick to inspect logs"),
                        palette.danger,
                    ),
                    InstanceState::Stopped { .. } => {
                        ("Instance stopped\nClick to inspect logs".into(), palette.ink_muted)
                    }
                    InstanceState::Running => {
                        ("waiting for the game window…".into(), palette.ink_muted)
                    }
                };
                painter.text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    msg,
                    egui::FontId::monospace(11.0),
                    msg_color,
                );
            }

            // Activity overlay pill on top-left of thumbnail
            if let Some((pill_text, pill_color)) = activity_pill(s, tel, log, palette) {
                draw_overlay_pill(
                    &painter,
                    rect.left_top() + egui::vec2(6.0, 6.0),
                    egui::Align2::LEFT_TOP,
                    &pill_text,
                    pill_color,
                );
            }

            if resp.hovered() {
                painter.rect_stroke(
                    rect,
                    CornerRadius::ZERO,
                    Stroke::new(1.0_f32, palette.focus),
                    egui::StrokeKind::Inside,
                );
            }
            let hover_hint = if is_live {
                "Click to bring this game to the front"
            } else {
                "Click to open logs in Console"
            };
            if resp.on_hover_text(hover_hint).clicked() {
                if is_live {
                    actions.push(WallAction::Show(s.profile_id.clone()));
                } else {
                    actions.push(WallAction::OpenConsole(s.profile_id.clone()));
                }
            }
            ui.add_space(4.0);

            // Row 3A: Account, uptime, PID, re-attached
            let mut info = format!(
                "{} · up {}",
                s.account_name,
                format_playtime(s.elapsed_secs().max(0) as u64)
            );
            if let Some(pid) = s.pid {
                info.push_str(&format!(" · pid {pid}"));
            }
            if s.adopted {
                info.push_str(" · re-attached");
            }
            ui.add(
                egui::Label::new(
                    RichText::new(info)
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_dim),
                )
                .truncate(),
            );

            // Row 3B: Live RAM / CPU & error/warning counters
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if is_live {
                    let max_mb = profile.map(|p| p.memory_max_mb as u64);
                    match (tel.and_then(|t| t.memory_mb), max_mb) {
                        (Some(mem), Some(max)) if max > 0 => {
                            let pct = (mem as f32 / max as f32) * 100.0;
                            let col = if pct >= 95.0 {
                                palette.danger
                            } else if pct >= 85.0 {
                                palette.warn
                            } else {
                                palette.ink_dim
                            };
                            ui.label(
                                RichText::new(format!("RAM {mem}/{max}M"))
                                    .monospace()
                                    .size(10.5)
                                    .color(col),
                            );
                        }
                        (Some(mem), _) => {
                            ui.label(
                                RichText::new(format!("RAM {mem}M"))
                                    .monospace()
                                    .size(10.5)
                                    .color(palette.ink_dim),
                            );
                        }
                        (None, Some(max)) => {
                            ui.label(
                                RichText::new(format!("HEAP {max}M"))
                                    .monospace()
                                    .size(10.5)
                                    .color(palette.ink_muted),
                            );
                        }
                        (None, None) => {}
                    }

                    if let Some(cpu) = tel.and_then(|t| t.cpu_pct) {
                        let col = if cpu >= 50.0 {
                            palette.warn
                        } else {
                            palette.ink_dim
                        };
                        let text = if cpu < 10.0 {
                            format!("CPU {cpu:.1}%")
                        } else {
                            format!("CPU {cpu:.0}%")
                        };
                        ui.label(RichText::new(text).monospace().size(10.5).color(col));
                    }
                } else {
                    ui.label(
                        RichText::new(format!("{} log lines", s.logs.len()))
                            .monospace()
                            .size(10.5)
                            .color(palette.ink_muted),
                    );
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if log.warnings > 0 {
                        let resp = ui.add(
                            egui::Button::new(
                                RichText::new(format!("WARN {}", log.warnings))
                                    .monospace()
                                    .size(10.0)
                                    .strong()
                                    .color(palette.warn),
                            )
                            .fill(palette.warn_bg)
                            .stroke(Stroke::new(1.0_f32, palette.warn.linear_multiply(0.45)))
                            .corner_radius(CornerRadius::ZERO),
                        );
                        if resp.on_hover_text("Open Console logs").clicked() {
                            actions.push(WallAction::OpenConsole(s.profile_id.clone()));
                        }
                    }
                    if log.errors > 0 {
                        let resp = ui.add(
                            egui::Button::new(
                                RichText::new(format!("ERR {}", log.errors))
                                    .monospace()
                                    .size(10.0)
                                    .strong()
                                    .color(palette.danger),
                            )
                            .fill(palette.danger_bg)
                            .stroke(Stroke::new(1.0_f32, palette.danger.linear_multiply(0.45)))
                            .corner_radius(CornerRadius::ZERO),
                        );
                        if resp.on_hover_text("Open Console logs").clicked() {
                            actions.push(WallAction::OpenConsole(s.profile_id.clone()));
                        }
                    }
                });
            });

            ui.add_space(3.0);

            // Row 4: Live status / latest log line strip (hover shows recent log tail + window title)
            let (strip_text, strip_color) = status_strip_text(s, tel, log, palette);
            let strip_resp = egui::Frame::NONE
                .fill(palette.panel)
                .stroke(Stroke::new(1.0_f32, palette.border))
                .inner_margin(Margin::symmetric(6, 3))
                .show(ui, |ui| {
                    ui.set_width((thumb.x - 14.0).max(40.0));
                    ui.add(
                        egui::Label::new(
                            RichText::new(strip_text)
                                .monospace()
                                .size(10.5)
                                .color(strip_color),
                        )
                        .truncate(),
                    )
                })
                .response;

            strip_resp.on_hover_ui(|ui| {
                ui.set_max_width(480.0);
                if let Some(title) = tel.and_then(|t| t.window_title.as_deref()) {
                    ui.label(
                        RichText::new(format!("Window: {title}"))
                            .monospace()
                            .size(11.0)
                            .strong()
                            .color(palette.ink),
                    );
                    ui.separator();
                }
                if log.recent_lines.is_empty() {
                    ui.label(
                        RichText::new("No log lines captured yet.")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                } else {
                    ui.label(
                        RichText::new("Recent logs:")
                            .monospace()
                            .size(10.5)
                            .strong()
                            .color(palette.ink_dim),
                    );
                    for line in &log.recent_lines {
                        let col = if is_error_line(line) {
                            palette.danger
                        } else if is_warn_line(line) {
                            palette.warn
                        } else {
                            palette.ink_dim
                        };
                        ui.label(RichText::new(line).monospace().size(10.5).color(col));
                    }
                }
            });

            ui.add_space(5.0);

            // Row 5: Action buttons
            ui.horizontal(|ui| {
                if is_live {
                    if hidden == Some(false) {
                        if theme::term_button(ui, palette, "HIDE", ButtonTone::Subtle).clicked() {
                            actions.push(WallAction::Hide(s.profile_id.clone()));
                        }
                    } else if theme::term_button(ui, palette, "SHOW", ButtonTone::Focus).clicked() {
                        actions.push(WallAction::Show(s.profile_id.clone()));
                    }
                    if theme::term_button(ui, palette, "LOGS", ButtonTone::Secondary).clicked() {
                        actions.push(WallAction::OpenConsole(s.profile_id.clone()));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::term_button(ui, palette, "STOP", ButtonTone::Danger).clicked() {
                            actions.push(WallAction::Stop(s.profile_id.clone()));
                        }
                    });
                } else {
                    if theme::term_button(ui, palette, "RESTART", ButtonTone::Focus).clicked() {
                        actions.push(WallAction::Restart(s.profile_id.clone()));
                    }
                    if theme::term_button(ui, palette, "LOGS", ButtonTone::Secondary).clicked() {
                        actions.push(WallAction::OpenConsole(s.profile_id.clone()));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::term_button(ui, palette, "DISMISS", ButtonTone::Subtle).clicked() {
                            to_dismiss.push(s.profile_id.clone());
                        }
                    });
                }
            });
        });
    }

    /// Tell the capture thread what to grab, and upload any new frames + telemetry.
    fn sync_with_capture(&mut self, ctx: &egui::Context, live: &[&InstanceStatus]) {
        let mut sh = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        sh.visible_until = Some(Instant::now() + Duration::from_millis(1500));
        sh.targets = live
            .iter()
            .filter(|s| s.state == InstanceState::Running)
            .filter_map(|s| s.pid.map(|p| (s.profile_id.clone(), p)))
            .collect();
        let wanted: HashSet<String> = sh.targets.iter().map(|(id, _)| id.clone()).collect();
        sh.frames.retain(|id, _| wanted.contains(id.as_str()));
        self.thumbs.retain(|id, _| wanted.contains(id.as_str()));
        self.telemetry.retain(|id, _| wanted.contains(id.as_str()));

        for (id, cap) in sh.frames.iter_mut() {
            self.telemetry.insert(id.clone(), cap.telemetry.clone());
            let Some(frame) = cap.frame.take() else { continue };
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
                    let tex = ctx.load_texture(format!("wall-{id}"), img, egui::TextureOptions::LINEAR);
                    self.thumbs.insert(id.clone(), Thumb { tex, at: cap.at });
                }
            }
        }
        drop(sh);
        // Keep the tiles' clocks, telemetry, and pictures ticking while the Wall is open.
        ctx.request_repaint_after(CAPTURE_EVERY);
    }
}

fn sort_rank(s: &InstanceStatus, is_bot: bool) -> u8 {
    match &s.state {
        InstanceState::Running | InstanceState::Preparing | InstanceState::Restarting { .. } => {
            if is_bot { 0 } else { 1 }
        }
        InstanceState::Failed { .. } => 2,
        InstanceState::Stopped { exit_code: Some(c) } if *c != 0 => 2,
        InstanceState::Stopped { .. } => 3,
    }
}

fn is_crashed_state(state: &InstanceState) -> bool {
    matches!(
        state,
        InstanceState::Failed { .. }
            | InstanceState::Stopped {
                exit_code: Some(1..) | Some(..=-1),
            }
    )
}

fn has_issue(s: &InstanceStatus, tel: Option<&Telemetry>, log: &LogSummary) -> bool {
    is_crashed_state(&s.state)
        || matches!(s.state, InstanceState::Restarting { .. })
        || tel.map(|t| t.hung).unwrap_or(false)
        || matches!(log.activity, Some(BotActivity::Disconnected(_)))
        || log.errors > 0
}

fn activity_pill(
    s: &InstanceStatus,
    tel: Option<&Telemetry>,
    log: &LogSummary,
    palette: &Palette,
) -> Option<(String, Color32)> {
    match &s.state {
        InstanceState::Failed { .. } => return Some(("FAILED".into(), palette.danger)),
        InstanceState::Stopped { exit_code: Some(c) } if *c != 0 => {
            return Some((format!("CRASHED ({c})"), palette.danger));
        }
        InstanceState::Stopped { .. } => return Some(("STOPPED".into(), palette.ink_muted)),
        InstanceState::Preparing => return Some(("PREPARING".into(), palette.warn)),
        InstanceState::Restarting { attempt, .. } => {
            return Some((format!("RESTARTING (#{attempt})"), palette.warn));
        }
        InstanceState::Running => {}
    }

    if tel.map(|t| t.hung).unwrap_or(false) {
        return Some(("NOT RESPONDING".into(), palette.danger));
    }

    match &log.activity {
        Some(BotActivity::Disconnected(_)) => Some(("DISCONNECTED".into(), palette.danger)),
        Some(BotActivity::Connecting(_)) => Some(("CONNECTING".into(), palette.warn)),
        Some(BotActivity::Stopping) => Some(("STOPPING".into(), palette.warn)),
        Some(BotActivity::InGame) => Some(("IN-GAME".into(), palette.player)),
        Some(BotActivity::Starting) | None => {
            if let Some(title) = tel.and_then(|t| t.window_title.as_deref()) {
                let lower = title.to_ascii_lowercase();
                if lower.contains("multiplayer") || lower.contains("singleplayer") {
                    return Some(("IN-GAME".into(), palette.player));
                }
            }
            None
        }
    }
}

fn status_strip_text(
    s: &InstanceStatus,
    tel: Option<&Telemetry>,
    log: &LogSummary,
    palette: &Palette,
) -> (String, Color32) {
    if let InstanceState::Failed { error } = &s.state {
        return (format!("✗ {error}"), palette.danger);
    }
    if tel.map(|t| t.hung).unwrap_or(false) {
        return ("✗ Window is not responding".into(), palette.danger);
    }
    if let Some(BotActivity::Disconnected(reason)) = &log.activity {
        let msg = reason
            .as_deref()
            .filter(|r| !r.is_empty())
            .unwrap_or("Disconnected from server");
        return (format!("✗ {msg}"), palette.danger);
    }
    if let Some(BotActivity::Connecting(Some(target))) = &log.activity {
        return (format!("… Connecting to {target}"), palette.warn);
    }
    if let InstanceState::Preparing = s.state
        && let Some(prog) = &s.progress
    {
        return (format!("… {prog}"), palette.warn);
    }
    if let InstanceState::Restarting { attempt, reason } = &s.state {
        return (format!("↻ Restarting (#{attempt}): {reason}"), palette.warn);
    }
    if let Some(last) = &log.last_line {
        let col = if log.last_issue.as_deref() == Some(last.as_str()) {
            palette.warn
        } else {
            palette.ink_dim
        };
        return (format!("› {last}"), col);
    }
    if let Some(title) = tel.and_then(|t| t.window_title.as_deref()) {
        return (format!("□ {title}"), palette.ink_dim);
    }
    ("› waiting for logs…".into(), palette.ink_muted)
}

fn draw_overlay_pill(
    painter: &egui::Painter,
    anchor: egui::Pos2,
    align: egui::Align2,
    text: &str,
    fg: Color32,
) {
    let font = egui::FontId::monospace(10.0);
    let galley = painter.layout_no_wrap(text.to_string(), font, fg);
    let pad = egui::vec2(5.0, 2.0);
    let size = galley.size() + pad * 2.0;
    let rect = align.anchor_size(anchor, size);
    painter.rect_filled(
        rect,
        CornerRadius::ZERO,
        Color32::from_rgba_unmultiplied(10, 12, 18, 215),
    );
    painter.rect_stroke(
        rect,
        CornerRadius::ZERO,
        Stroke::new(1.0_f32, fg.linear_multiply(0.6)),
        egui::StrokeKind::Inside,
    );
    painter.galley(rect.min + pad, galley, fg);
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let head: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{head}…")
    }
}

fn is_error_line(line: &str) -> bool {
    line.contains("/ERROR]")
        || line.contains("/FATAL]")
        || line.contains("Exception:")
        || line.contains("Caused by:")
        || line.starts_with("[MUB] Launch failed")
}

fn is_warn_line(line: &str) -> bool {
    line.contains("/WARN]")
}

/// Strip standard Minecraft log4j prefix `[HH:MM:SS] [Thread/LEVEL]: ` for compact display.
fn clean_log_line(line: &str) -> String {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some((_, after_ts)) = rest.split_once("] [")
        && let Some((_, msg)) = after_ts.split_once("]: ")
    {
        return msg.trim().to_string();
    }
    if let Some(msg) = trimmed.strip_prefix("[MUB] ") {
        return msg.trim().to_string();
    }
    trimmed.to_string()
}

/// Extract server address from standard Minecraft `Connecting to host, port` log lines.
fn parse_connecting_server(msg: &str) -> Option<String> {
    let idx = msg.find("Connecting to ")?;
    let rest = &msg[idx + "Connecting to ".len()..];
    let (host, port_part) = rest.split_once(',')?;
    let host = host.trim().trim_end_matches('.');
    let port = port_part
        .trim()
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_end_matches('.');
    if host.is_empty() {
        return None;
    }
    if port.is_empty() || port == "25565" {
        Some(host.to_string())
    } else {
        Some(format!("{host}:{port}"))
    }
}

fn analyze_logs(logs: &VecDeque<String>) -> LogSummary {
    let mut summary = LogSummary::default();

    for raw in logs {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cleaned = clean_log_line(trimmed);
        let lower = cleaned.to_ascii_lowercase();

        if is_error_line(trimmed) {
            summary.errors += 1;
            summary.last_issue = Some(cleaned.clone());
        } else if is_warn_line(trimmed) {
            summary.warnings += 1;
        }

        if let Some(srv) = parse_connecting_server(&cleaned) {
            summary.connected_server = Some(srv.clone());
            summary.activity = Some(BotActivity::Connecting(Some(srv)));
        } else if lower.contains("failed to connect to the server")
            || lower.contains("connection lost")
            || lower.contains("lost connection")
            || lower.contains("disconnected")
            || lower.contains("kicked")
            || lower.contains("internal exception:")
            || lower.contains("timed out")
        {
            summary.activity = Some(BotActivity::Disconnected(Some(cleaned.clone())));
            summary.last_issue = Some(cleaned.clone());
        } else if lower.contains("stopping!") {
            summary.activity = Some(BotActivity::Stopping);
        } else if lower.contains("joined the game")
            || lower.contains("joined game")
            || lower.contains("loaded ") && lower.contains("advancements")
            || lower.contains("[chat]")
            || lower.contains("logged in with entity id")
        {
            summary.activity = Some(BotActivity::InGame);
        } else if summary.activity.is_none()
            && (lower.contains("sound engine started") || lower.contains("created: "))
        {
            summary.activity = Some(BotActivity::Starting);
        }

        summary.last_line = Some(cleaned);
    }

    let tail_start = logs.len().saturating_sub(8);
    summary.recent_lines = logs
        .iter()
        .skip(tail_start)
        .map(|l| clean_log_line(l))
        .filter(|l| !l.is_empty())
        .collect();

    summary
}

fn capture_loop(shared: Arc<Mutex<Shared>>, ctx: egui::Context) {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get() as f64)
        .unwrap_or(1.0)
        .max(1.0);
    // (pid, cpu_time_100ns, sampled_at)
    let mut prev_cpu: HashMap<String, (u32, u64, Instant)> = HashMap::new();

    loop {
        std::thread::sleep(CAPTURE_EVERY);
        let targets = {
            let sh = shared.lock().unwrap_or_else(|e| e.into_inner());
            match sh.visible_until {
                Some(t) if Instant::now() < t => sh.targets.clone(),
                _ => continue,
            }
        };
        if targets.is_empty() {
            prev_cpu.clear();
            continue;
        }
        let active_ids: HashSet<&str> = targets.iter().map(|(id, _)| id.as_str()).collect();
        prev_cpu.retain(|id, _| active_ids.contains(id.as_str()));

        let mut got = Vec::with_capacity(targets.len());
        for (id, pid) in targets {
            let now = Instant::now();
            let (frame, hidden, hung, window_title) = match window::main_window(pid) {
                Some(h) => (
                    window::capture(h, THUMB_W),
                    Some(window::is_hidden(h)),
                    window::is_hung(h),
                    window::window_title(h),
                ),
                None => (None, None, false, None),
            };
            let memory_mb = window::process_memory_bytes(pid).map(|b| b / (1024 * 1024));
            let cpu_pct = window::process_cpu_time_100ns(pid).and_then(|cpu_now| {
                let res = prev_cpu.get(&id).and_then(|&(old_pid, old_cpu, old_at)| {
                    if old_pid != pid {
                        return None;
                    }
                    let dt = now.duration_since(old_at).as_secs_f64();
                    if dt <= 0.05 {
                        return None;
                    }
                    let dcpu_secs = cpu_now.saturating_sub(old_cpu) as f64 / 10_000_000.0;
                    Some(((dcpu_secs / (dt * cores)) * 100.0).clamp(0.0, 100.0) as f32)
                });
                prev_cpu.insert(id.clone(), (pid, cpu_now, now));
                res
            });
            got.push((
                id,
                frame,
                Telemetry {
                    hidden,
                    hung,
                    window_title,
                    memory_mb,
                    cpu_pct,
                },
            ));
        }
        {
            let mut sh = shared.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            for (id, frame, telemetry) in got {
                let entry = sh.frames.entry(id).or_insert(Captured {
                    frame: None,
                    telemetry: telemetry.clone(),
                    at: now,
                });
                entry.telemetry = telemetry;
                if frame.is_some() {
                    entry.frame = frame;
                    entry.at = now;
                }
            }
        }
        ctx.request_repaint();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_log_line_strips_mc_prefix() {
        assert_eq!(
            clean_log_line("[12:34:56] [Render thread/INFO]: Connecting to play.example.net, 25565"),
            "Connecting to play.example.net, 25565"
        );
        assert_eq!(
            clean_log_line("[MUB] Launched 'bot01'"),
            "Launched 'bot01'"
        );
    }

    #[test]
    fn parse_connecting_server_extracts_host_and_port() {
        assert_eq!(
            parse_connecting_server("Connecting to play.example.net, 25565"),
            Some("play.example.net".into())
        );
        assert_eq!(
            parse_connecting_server("Connecting to 127.0.0.1, 25566"),
            Some("127.0.0.1:25566".into())
        );
    }

    #[test]
    fn analyze_logs_tracks_activity_and_counts() {
        let mut logs = VecDeque::new();
        logs.push_back("[12:00:01] [Render thread/INFO]: Connecting to mc.test.org, 25565".into());
        logs.push_back("[12:00:02] [Render thread/WARN]: Minor warning".into());
        logs.push_back("[12:00:03] [Render thread/INFO]: [CHAT] Bot01 joined the game".into());
        let summary = analyze_logs(&logs);
        assert_eq!(summary.connected_server.as_deref(), Some("mc.test.org"));
        assert_eq!(summary.warnings, 1);
        assert_eq!(summary.errors, 0);
        assert_eq!(summary.activity, Some(BotActivity::InGame));

        logs.push_back("[12:00:10] [Netty Client IO #1/ERROR]: Disconnected: Timed out".into());
        let summary2 = analyze_logs(&logs);
        assert_eq!(summary2.errors, 1);
        assert!(matches!(summary2.activity, Some(BotActivity::Disconnected(_))));
    }
}
