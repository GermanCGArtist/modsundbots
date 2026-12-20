use eframe::egui;

use crate::widgets::theme::{self, Palette};

use super::MubApp;

pub fn task_bar(ui: &mut egui::Ui, palette: &Palette, title: &str, fraction: Option<f32>) {
    let text = fraction.map_or_else(
        || title.to_owned(),
        |f| format!("{:.0}% {title}", f * 100.0),
    );
    ui.add(egui::Label::new(egui::RichText::new(text).size(11.0).color(palette.ink)).truncate())
        .on_hover_text(title);
    let fraction = fraction.unwrap_or_else(|| {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(100));
        0.2 + 0.6 * (ui.input(|i| i.time) as f32 * 1.4).sin().abs()
    });
    theme::term_progress_bar(ui, palette, fraction, ui.available_width());
}

pub fn show_tasks(app: &mut MubApp, ui: &mut egui::Ui, palette: &Palette) {
    egui::ScrollArea::vertical()
        .id_salt("fleet_tasks")
        .max_height(280.0)
        .show(ui, |ui| {
            if app.archive.job_running {
                app.archive.ui_active_job_banner(ui, palette);
            }
            if app.mods_view.install_progress.is_empty()
                && let Some((fraction, message)) = &app.discover_task
            {
                task_bar(ui, palette, message, Some(*fraction));
            }
            if app.instance_detail.update_progress.is_empty()
                && let Some((fraction, message)) = &app.instance_task
            {
                task_bar(ui, palette, message, Some(*fraction));
            }
            let mut installs: Vec<_> = app.mods_view.install_progress.iter().collect();
            installs.sort_unstable_by_key(|(name, _)| *name);
            for (name, progress) in installs {
                task_bar(ui, palette, &format!("Install {name}"), progress.fraction());
            }
            let mut updates: Vec<_> = app.instance_detail.update_progress.iter().collect();
            updates.sort_unstable_by_key(|((_, name), _)| name);
            for ((_, name), progress) in updates {
                task_bar(ui, palette, &format!("Update {name}"), progress.fraction());
            }
            for profile in &app.profiles.profiles {
                if profile.kind == mub_core::ProfileKind::Bot
                    && let Some(status) = app.statuses.get(&profile.id)
                    && matches!(status.state, mub_core::InstanceState::Running)
                    && let Some((objective, fraction)) = app.wall.task_progress(status)
                {
                    task_bar(
                        ui,
                        palette,
                        &format!("{} · {objective}", profile.name),
                        Some(fraction),
                    );
                }
            }
            if app.replays.splicing {
                let progress = app.replays.splice_progress.as_ref();
                let label = progress.map_or_else(
                    || "Preparing replay splice".to_owned(),
                    |p| format!("Replay splice · {}", p.message),
                );
                task_bar(ui, palette, &label, progress.map(|p| p.fraction));
            }
        });
}
