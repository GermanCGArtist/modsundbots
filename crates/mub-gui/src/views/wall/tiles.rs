use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Sense, Stroke};
use mub_core::{BotActivity, BotTelemetry, InstanceState, InstanceStatus, LogSummary, Profile};

use super::WallAction;
use super::capture::{THUMB_W, Thumb, WindowTelemetry};
use super::telemetry::{is_error_line, is_warn_line};
use crate::widgets::format::{format_playtime, truncate_chars};
use crate::widgets::theme::{self, ButtonTone, Palette};

pub struct TileViewItem<'a> {
    pub status: &'a InstanceStatus,
    pub profile: Option<&'a Profile>,
    pub is_bot: bool,
    pub log: &'a LogSummary,
    pub bot_tel: Option<&'a BotTelemetry>,
    pub win_tel: Option<&'a WindowTelemetry>,
    pub thumb: Option<&'a Thumb>,
    pub highlighted: bool,
}

pub fn render_tile(
    ui: &mut egui::Ui,
    palette: &Palette,
    item: TileViewItem<'_>,
    actions: &mut Vec<WallAction>,
    to_dismiss: &mut Vec<String>,
) {
    let s = item.status;
    let profile = item.profile;
    let log = item.log;
    let tel = item.win_tel;
    let bot_tel = item.bot_tel;

    let thumb_size = egui::vec2(THUMB_W as f32, THUMB_W as f32 * 9.0 / 16.0);
    let hidden = tel.and_then(|t| t.hidden);
    let hung = tel.map(|t| t.hung).unwrap_or(false);
    let is_live = s.state.is_active();
    let is_crashed = is_crashed_state(&s.state);
    let is_disconnected = matches!(log.activity, Some(BotActivity::Disconnected(_)));
    let tile_has_issue = has_issue(s, tel, log);

    let border = if item.highlighted {
        palette.focus
    } else if is_crashed || hung || is_disconnected {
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
        ui.set_width(thumb_size.x);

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
            if item.is_bot {
                theme::term_badge(ui, "BOT", palette.bot, palette.bot_bg);
            } else {
                theme::term_badge(ui, "PLAYER", palette.player, palette.player_bg);
            }
            if profile.is_some_and(|p| p.auto_restart) {
                theme::term_badge(ui, "AUTO", palette.warn, palette.warn_bg);
            }
            ui.with_layout(
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| match (&s.state, hung, hidden) {
                    (InstanceState::Failed { .. }, _, _) => {
                        theme::term_badge(ui, "FAILED", palette.danger, palette.danger_bg)
                    }
                    (InstanceState::Stopped { exit_code: Some(c) }, _, _) if *c != 0 => {
                        theme::term_badge(
                            ui,
                            &format!("EXIT {c}"),
                            palette.danger,
                            palette.danger_bg,
                        )
                    }
                    (InstanceState::Stopped { .. }, _, _) => {
                        theme::term_badge(ui, "STOPPED", palette.ink_muted, palette.raised)
                    }
                    (InstanceState::Preparing, _, _) => {
                        theme::term_badge(ui, "STARTING", palette.warn, palette.warn_bg)
                    }
                    (InstanceState::Restarting { attempt, .. }, _, _) => theme::term_badge(
                        ui,
                        &format!("RETRY #{attempt}"),
                        palette.warn,
                        palette.warn_bg,
                    ),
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
                },
            );
        });

        // Row 2: Profile & server context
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
        if let Some(g) = profile
            .and_then(|p| p.group.as_deref())
            .filter(|g| !g.trim().is_empty())
        {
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

        // Picture thumbnail
        let (rect, resp) = ui.allocate_exact_size(thumb_size, Sense::click());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, CornerRadius::ZERO, Color32::from_gray(12));
        if is_live && let Some(t) = item.thumb {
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
                    format!(
                        "Auto-restarting (#{attempt})…\n{}",
                        truncate_chars(reason, 64)
                    ),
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
                InstanceState::Stopped { .. } => (
                    "Instance stopped\nClick to inspect logs".into(),
                    palette.ink_muted,
                ),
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

        if let Some((pill_text, pill_color)) = activity_pill(s, tel, log, palette) {
            draw_overlay_pill(
                &painter,
                rect.left_top() + egui::vec2(6.0, 6.0),
                egui::Align2::LEFT_TOP,
                &pill_text,
                pill_color,
            );
        }

        // Top-right XYZ / dimension overlay badge on thumbnail if reported
        if let Some(bt) = bot_tel
            && let Some(pos) = bt.position
        {
            let dim_short = bt.dimension.as_deref().map(short_dim_label).unwrap_or("");
            let coord_pill = if dim_short.is_empty() {
                format!("{:.0}, {:.0}, {:.0}", pos.x, pos.y, pos.z)
            } else {
                format!("{dim_short} {:.0},{:.0},{:.0}", pos.x, pos.y, pos.z)
            };
            draw_overlay_pill(
                &painter,
                rect.right_top() - egui::vec2(6.0, -6.0),
                egui::Align2::RIGHT_TOP,
                &coord_pill,
                palette.focus,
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

        // Row 3A: Account, uptime, PID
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

        // Row 3C: Live Bot Telemetry (objective + progress bar)
        if let Some(bt) = bot_tel
            && (bt.objective.is_some() || bt.progress.is_some())
        {
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                let obj = bt.objective.as_deref().unwrap_or("Active task");
                let lbl = if let Some(phase) = &bt.phase {
                    format!("{phase}: {obj}")
                } else {
                    obj.to_string()
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(truncate_chars(&lbl, 34))
                            .monospace()
                            .size(10.5)
                            .color(palette.bot),
                    )
                    .truncate(),
                );
                if let Some(prog) = bt.progress {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        theme::term_progress_bar(ui, palette, prog.clamp(0.0, 1.0), 70.0);
                    });
                }
            });
        }

        ui.add_space(3.0);

        // Row 4: Live status / latest log line strip
        let (strip_text, strip_color) = status_strip_text(s, tel, log, palette);
        let strip_resp = egui::Frame::NONE
            .fill(palette.panel)
            .stroke(Stroke::new(1.0_f32, palette.border))
            .inner_margin(Margin::symmetric(6, 3))
            .show(ui, |ui| {
                ui.set_width((thumb_size.x - 14.0).max(40.0));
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
            if let Some(bt) = bot_tel {
                ui.label(
                    RichText::new(format!("Telemetry source: {}", bt.source.label()))
                        .monospace()
                        .size(10.5)
                        .color(palette.focus),
                );
                if let Some(pos) = bt.position {
                    ui.label(
                        RichText::new(format!(
                            "Position: {:.1}, {:.1}, {:.1}{}",
                            pos.x,
                            pos.y,
                            pos.z,
                            bt.dimension
                                .as_deref()
                                .map(|d| format!(" ({d})"))
                                .unwrap_or_default()
                        ))
                        .monospace()
                        .size(10.5)
                        .color(palette.ink_dim),
                    );
                }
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
                if tile_has_issue
                    && theme::term_button(ui, palette, "DIAG", ButtonTone::Warn)
                        .on_hover_text("Copy diagnostics bundle to clipboard")
                        .clicked()
                {
                    actions.push(WallAction::CopyDiagnostics(s.profile_id.clone()));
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
                if tile_has_issue
                    && theme::term_button(ui, palette, "DIAG", ButtonTone::Warn)
                        .on_hover_text("Copy diagnostics bundle to clipboard")
                        .clicked()
                {
                    actions.push(WallAction::CopyDiagnostics(s.profile_id.clone()));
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

fn short_dim_label(dim: &str) -> &'static str {
    let lower = dim.to_ascii_lowercase();
    if lower.contains("nether") {
        "NETHER"
    } else if lower.contains("end") {
        "END"
    } else if lower.contains("overworld") {
        "OW"
    } else {
        ""
    }
}

pub fn sort_rank(s: &InstanceStatus, is_bot: bool) -> u8 {
    match &s.state {
        InstanceState::Running | InstanceState::Preparing | InstanceState::Restarting { .. } => {
            if is_bot {
                0
            } else {
                1
            }
        }
        InstanceState::Failed { .. } => 2,
        InstanceState::Stopped { exit_code: Some(c) } if *c != 0 => 2,
        InstanceState::Stopped { .. } => 3,
    }
}

pub fn is_crashed_state(state: &InstanceState) -> bool {
    matches!(
        state,
        InstanceState::Failed { .. }
            | InstanceState::Stopped {
                exit_code: Some(1..) | Some(..=-1),
            }
    )
}

pub fn has_issue(s: &InstanceStatus, tel: Option<&WindowTelemetry>, log: &LogSummary) -> bool {
    is_crashed_state(&s.state)
        || matches!(s.state, InstanceState::Restarting { .. })
        || tel.map(|t| t.hung).unwrap_or(false)
        || matches!(log.activity, Some(BotActivity::Disconnected(_)))
        || log.errors > 0
}

fn activity_pill(
    s: &InstanceStatus,
    tel: Option<&WindowTelemetry>,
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
    tel: Option<&WindowTelemetry>,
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
