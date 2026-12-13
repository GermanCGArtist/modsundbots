use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Local, Utc};
use eframe::egui::{
    self, Color32, CornerRadius, FontId, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Vec2,
};
use mub_core::{
    LauncherSettings, ProfileKind, ProfileStore, ReplayClip, ReplaySession, ReplaySessionStatus,
};

use crate::widgets::format::format_bytes;
use crate::widgets::theme::Palette;

pub(super) struct TargetChoice {
    pub(super) query: String,
    pub(super) label: String,
}

pub(super) fn build_target_choices(
    profiles: &ProfileStore,
    settings: &LauncherSettings,
) -> Vec<TargetChoice> {
    let mut out = Vec::new();
    for p in &profiles.profiles {
        if p.kind == ProfileKind::Player {
            out.push(TargetChoice {
                query: p.id.clone(),
                label: format!("MUB Player: {}", p.name),
            });
        }
    }
    for ext in &settings.replay_external_targets {
        out.push(TargetChoice {
            query: ext.id.clone(),
            label: format!("{}: {}", ext.source.to_ascii_uppercase(), ext.name),
        });
    }
    out
}

pub(super) fn bot_color(bot: &str, p: &Palette) -> Color32 {
    let cols = [p.player, p.bot, p.mr, p.cf, p.focus, p.meta];
    let hash: usize = bot.bytes().fold(0usize, |acc, b| {
        acc.wrapping_mul(31).wrapping_add(b as usize)
    });
    cols[hash % cols.len()]
}

pub(super) fn status_badge_style(
    status: ReplaySessionStatus,
    p: &Palette,
) -> (&'static str, Color32, Color32) {
    match status {
        ReplaySessionStatus::Live => ("● LIVE", p.danger, p.danger_bg),
        ReplaySessionStatus::Ready => ("READY", p.focus, p.focus_bg),
        ReplaySessionStatus::Partial => ("PARTIAL", p.warn, p.warn_bg),
        ReplaySessionStatus::Spliced => ("✓ SPLICED", p.mr, p.mr_bg),
    }
}

pub(super) fn reason_color(reason: &str, p: &Palette) -> Color32 {
    if reason.contains("KICK") || reason.contains("FAIL") || reason.contains("RECOVER") {
        p.danger
    } else if reason.contains("HANDOFF") {
        p.bot
    } else if reason.contains("DONE") {
        p.mr
    } else if reason.contains("SWITCH") || reason.contains("PAUSE") {
        p.warn
    } else {
        p.player
    }
}

pub(super) fn clip_duration_ms(clip: &ReplayClip) -> i64 {
    let span = clip.sidecar.end_utc_ms - clip.sidecar.start_utc_ms;
    if span > 0 {
        span
    } else {
        (clip.sidecar.duration_ticks as i64) * 50
    }
}

pub(super) fn fmt_duration_ms(ms: i64) -> String {
    let secs = (ms / 1000).max(0);
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

pub(super) fn fmt_time_window(start_ms: i64, end_ms: i64) -> String {
    let fmt = |ms: i64| -> String {
        DateTime::<Utc>::from_timestamp_millis(ms)
            .map(|dt| dt.with_timezone(&Local).format("%H:%M").to_string())
            .unwrap_or_else(|| "--:--".into())
    };
    format!("{}–{}", fmt(start_ms), fmt(end_ms))
}

pub(super) fn fmt_bytes(bytes: u64) -> String {
    format_bytes(bytes)
}

pub(super) fn paint_spatial_map(
    ui: &mut egui::Ui,
    palette: &Palette,
    clips: &[ReplayClip],
    excluded: &HashSet<String>,
    selected_idx: usize,
    width: f32,
    height: f32,
) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width.max(120.0), height), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter_at(rect);
    p.rect_filled(rect, CornerRadius::ZERO, palette.bg);

    let step = 24.0_f32;
    let mut gx = rect.left() + step;
    while gx < rect.right() {
        p.line_segment(
            [Pos2::new(gx, rect.top()), Pos2::new(gx, rect.bottom())],
            Stroke::new(1.0_f32, palette.border),
        );
        gx += step;
    }
    let mut gy = rect.top() + step;
    while gy < rect.bottom() {
        p.line_segment(
            [Pos2::new(rect.left(), gy), Pos2::new(rect.right(), gy)],
            Stroke::new(1.0_f32, palette.border),
        );
        gy += step;
    }

    let mut all_pts: Vec<(f32, f32)> = Vec::new();
    for c in clips {
        for s in &c.sidecar.path_samples {
            all_pts.push((s.x as f32, s.z as f32));
        }
        for ch in &c.sidecar.chunks_worked {
            all_pts.push(((ch[0] * 16 + 8) as f32, (ch[1] * 16 + 8) as f32));
        }
    }

    if all_pts.is_empty() {
        p.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "No spatial path samples in clips",
            FontId::monospace(10.5),
            palette.ink_muted,
        );
        p.rect_stroke(
            rect,
            CornerRadius::ZERO,
            Stroke::new(1.0_f32, palette.border_hi),
            StrokeKind::Inside,
        );
        return;
    }

    let mut min_x = f32::MAX;
    let mut max_x = f32::MIN;
    let mut min_z = f32::MAX;
    let mut max_z = f32::MIN;
    for &(x, z) in &all_pts {
        min_x = min_x.min(x);
        max_x = max_x.max(x);
        min_z = min_z.min(z);
        max_z = max_z.max(z);
    }
    let pad = 24.0_f32;
    let span_x = (max_x - min_x).max(32.0);
    let span_z = (max_z - min_z).max(32.0);
    let to_screen = |x: f32, z: f32| -> Pos2 {
        let nx = (x - min_x) / span_x;
        let nz = (z - min_z) / span_z;
        Pos2::new(
            rect.left() + pad + nx * (rect.width() - pad * 2.0),
            rect.top() + pad + nz * (rect.height() - pad * 2.0),
        )
    };

    if let Some(active) = clips.get(selected_idx)
        && let Some(pt) = active
            .sidecar
            .path_samples
            .last()
            .map(|s| (s.x as f32, s.z as f32))
            .or_else(|| {
                active
                    .sidecar
                    .chunks_worked
                    .first()
                    .map(|c| ((c[0] * 16 + 8) as f32, (c[1] * 16 + 8) as f32))
            })
    {
        let center = to_screen(pt.0, pt.1);
        let col = bot_color(&active.sidecar.bot_name, palette);
        let fill = Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), 26);
        p.circle(center, 44.0, fill, Stroke::new(1.0_f32, col));
    }

    let mut prev_end: Option<(Pos2, &str)> = None;
    for (idx, clip) in clips.iter().enumerate() {
        let col = bot_color(&clip.sidecar.bot_name, palette);
        let is_inc = clip.zip_exists && !excluded.contains(&clip.clip_id);
        let alpha = if !is_inc {
            70
        } else if idx == selected_idx {
            255
        } else {
            175
        };
        let draw_col = Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), alpha);
        let pts: Vec<Pos2> = if !clip.sidecar.path_samples.is_empty() {
            clip.sidecar
                .path_samples
                .iter()
                .map(|s| to_screen(s.x as f32, s.z as f32))
                .collect()
        } else {
            clip.sidecar
                .chunks_worked
                .iter()
                .map(|c| to_screen((c[0] * 16 + 8) as f32, (c[1] * 16 + 8) as f32))
                .collect()
        };
        if pts.is_empty() {
            continue;
        }
        if let Some((pe, pb)) = prev_end
            && pb != clip.sidecar.bot_name
        {
            p.line_segment([pe, pts[0]], Stroke::new(1.2_f32, palette.warn));
        }
        if pts.len() >= 2 {
            let stroke_w = if idx == selected_idx {
                3.0_f32
            } else {
                1.8_f32
            };
            p.add(egui::Shape::line(
                pts.clone(),
                Stroke::new(stroke_w, draw_col),
            ));
        }
        let mid = pts[pts.len() / 2];
        p.circle_filled(mid, if idx == selected_idx { 4.5 } else { 2.8 }, draw_col);
        prev_end = Some((*pts.last().unwrap(), clip.sidecar.bot_name.as_str()));
    }

    p.rect_stroke(
        rect,
        CornerRadius::ZERO,
        Stroke::new(1.0_f32, palette.border_hi),
        StrokeKind::Inside,
    );
}

pub(super) fn paint_timeline_strip(
    ui: &mut egui::Ui,
    palette: &Palette,
    session: &ReplaySession,
    clips: &[ReplayClip],
    excluded: &HashSet<String>,
    selected_idx: usize,
) -> Option<(Option<usize>, Option<String>)> {
    if clips.is_empty() {
        ui.label(
            RichText::new("No clips in timeline yet.")
                .monospace()
                .size(11.0)
                .color(palette.ink_muted),
        );
        return None;
    }

    let gap_before: HashMap<&str, i64> = session
        .gaps
        .iter()
        .map(|g| (g.before_clip_id.as_str(), g.duration_ms))
        .collect();

    let total_dur: f32 = clips
        .iter()
        .map(|c| (clip_duration_ms(c).max(5_000)) as f32)
        .sum::<f32>()
        .max(1.0);
    let gap_count = clips
        .iter()
        .filter(|c| gap_before.contains_key(c.clip_id.as_str()))
        .count();
    let gap_w = 28.0_f32;
    let spacing = 3.0_f32;
    let min_clip_w = 48.0_f32;
    let avail_w = ui.available_width().max(180.0);
    let fixed_w =
        (gap_count as f32) * (gap_w + spacing) + (clips.len().saturating_sub(1) as f32) * spacing;
    let usable_w = (avail_w - fixed_w).max(80.0);
    let clip_widths: Vec<f32> = clips
        .iter()
        .map(|c| {
            let frac = (clip_duration_ms(c).max(5_000) as f32) / total_dur;
            (usable_w * frac).max(min_clip_w)
        })
        .collect();
    let total_w = (clip_widths.iter().sum::<f32>() + fixed_w).max(avail_w);
    let height = 46.0_f32;

    let mut clicked_idx = None;
    let mut toggled_id = None;

    egui::ScrollArea::horizontal()
        .id_salt(("timeline_strip_scroll", &session.session_id))
        .auto_shrink([false, true])
        .show(ui, |ui| {
            let (outer_rect, _) =
                ui.allocate_exact_size(Vec2::new(total_w, height), Sense::hover());
            let mut cursor_x = outer_rect.left();

            for (idx, (clip, &w)) in clips.iter().zip(clip_widths.iter()).enumerate() {
                if let Some(&g_ms) = gap_before.get(clip.clip_id.as_str()) {
                    let grect = Rect::from_min_size(
                        Pos2::new(cursor_x, outer_rect.top()),
                        Vec2::new(gap_w, height),
                    );
                    let p = ui.painter();
                    p.rect_filled(grect, CornerRadius::ZERO, palette.danger_bg);
                    p.rect_stroke(
                        grect,
                        CornerRadius::ZERO,
                        Stroke::new(1.0_f32, palette.danger),
                        StrokeKind::Inside,
                    );
                    p.text(
                        grect.center(),
                        egui::Align2::CENTER_CENTER,
                        format!("{}s", g_ms / 1000),
                        FontId::monospace(9.5),
                        palette.danger,
                    );
                    cursor_x += gap_w + spacing;
                }

                let rect = Rect::from_min_size(
                    Pos2::new(cursor_x, outer_rect.top()),
                    Vec2::new(w, height),
                );
                let resp = ui.interact(
                    rect,
                    ui.id().with(("tl_clip", &clip.clip_id)),
                    Sense::click(),
                );
                if resp.clicked() {
                    clicked_idx = Some(idx);
                }
                if resp.secondary_clicked() {
                    toggled_id = Some(clip.clip_id.clone());
                }

                let col = bot_color(&clip.sidecar.bot_name, palette);
                let inc = clip.zip_exists && !excluded.contains(&clip.clip_id);
                let fill = if inc {
                    Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), 44)
                } else {
                    palette.bg
                };
                let border_col = if idx == selected_idx {
                    palette.ink
                } else if inc {
                    col
                } else {
                    palette.border
                };
                let stroke_w = if idx == selected_idx {
                    2.0_f32
                } else {
                    1.0_f32
                };

                let p = ui.painter_at(rect);
                p.rect_filled(rect, CornerRadius::ZERO, fill);
                if !inc {
                    let mut hx = rect.left() - height;
                    while hx < rect.right() {
                        p.line_segment(
                            [
                                Pos2::new(hx, rect.bottom()),
                                Pos2::new(hx + height, rect.top()),
                            ],
                            Stroke::new(1.0_f32, palette.border),
                        );
                        hx += 9.0;
                    }
                }
                p.rect_stroke(
                    rect,
                    CornerRadius::ZERO,
                    Stroke::new(stroke_w, border_col),
                    StrokeKind::Inside,
                );

                let top_lbl = if w > 80.0 {
                    format!("#{:02} {}", clip.sidecar.segment_seq, clip.sidecar.bot_name)
                } else {
                    format!("#{:02}", clip.sidecar.segment_seq)
                };
                let top_text_clip = Rect::from_min_max(
                    rect.min,
                    Pos2::new((rect.right() - 13.0).max(rect.left()), rect.bottom()),
                );
                ui.painter_at(top_text_clip).text(
                    Pos2::new(rect.left() + 5.0, rect.top() + 6.0),
                    egui::Align2::LEFT_TOP,
                    top_lbl,
                    FontId::monospace(10.0),
                    if inc { palette.ink } else { palette.ink_muted },
                );
                p.text(
                    Pos2::new(rect.left() + 5.0, rect.bottom() - 6.0),
                    egui::Align2::LEFT_BOTTOM,
                    fmt_duration_ms(clip_duration_ms(clip)),
                    FontId::monospace(9.5),
                    palette.ink_dim,
                );

                let r_col = reason_color(&clip.sidecar.end_reason.to_ascii_uppercase(), palette);
                p.circle_filled(Pos2::new(rect.right() - 7.0, rect.top() + 10.0), 3.0, r_col);

                resp.on_hover_text(format!(
                    "#{:02} {} · {} · {} ({})\nLeft-click: inspect · Right-click: include/exclude",
                    clip.sidecar.segment_seq,
                    clip.sidecar.bot_name,
                    fmt_duration_ms(clip_duration_ms(clip)),
                    fmt_bytes(clip.file_size_bytes),
                    clip.sidecar.end_reason
                ));

                cursor_x += w + spacing;
            }
        });

    if clicked_idx.is_some() || toggled_id.is_some() {
        Some((clicked_idx, toggled_id))
    } else {
        None
    }
}
