use eframe::egui::{self, Color32, RichText};
use mub_core::{
    ContentKind, ContentSource, ContentUpdateInfo, InstalledContentItem, Profile,
    remove_installed_content, toggle_installed_content,
};

use super::{ContentFilterKind, InstanceAction, InstanceDetailState};
use crate::app::{AppCtx, ToastTone};
use crate::widgets::format::{format_bytes, format_dl_progress};
use crate::widgets::theme::{self, ButtonTone};

impl InstanceDetailState {
    pub(super) fn ui_content_tab(
        &mut self,
        ui: &mut egui::Ui,
        app: &AppCtx<'_>,
        profile: &Profile,
        actions: &mut Vec<InstanceAction>,
    ) {
        let palette = app.palette;
        let paths = app.paths;
        // Kind filter pills
        ui.horizontal_wrapped(|ui| {
            let filters = [
                (ContentFilterKind::All, "ALL"),
                (ContentFilterKind::Mod, "MODS"),
                (ContentFilterKind::ResourcePack, "RESOURCE PACKS"),
                (ContentFilterKind::Shader, "SHADERS"),
                (ContentFilterKind::DataPack, "DATA PACKS"),
            ];
            for (fk, lbl) in filters {
                let active = self.content_filter == fk;
                let tone = if active {
                    ButtonTone::Focus
                } else {
                    ButtonTone::Subtle
                };
                if theme::term_button(ui, palette, lbl, tone).clicked() {
                    self.content_filter = fk;
                }
            }
        });
        ui.add_space(6.0);

        let filtered: Vec<InstalledContentItem> = self
            .cached_content
            .iter()
            .filter(|item| match self.content_filter {
                ContentFilterKind::All => true,
                ContentFilterKind::Mod => item.kind == ContentKind::Mod,
                ContentFilterKind::ResourcePack => item.kind == ContentKind::ResourcePack,
                ContentFilterKind::Shader => item.kind == ContentKind::Shader,
                ContentFilterKind::DataPack => item.kind == ContentKind::DataPack,
            })
            .cloned()
            .collect();

        if filtered.is_empty() {
            theme::term_surface(ui, palette, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    ui.add_space(18.0);
                    ui.label(
                        RichText::new("No content installed in this view.")
                            .monospace()
                            .color(palette.ink_muted),
                    );
                    ui.add_space(6.0);
                    if theme::term_button(ui, palette, "[+] BROWSE CATALOG", ButtonTone::Focus)
                        .clicked()
                    {
                        actions.push(InstanceAction::AddContent(profile.id.clone()));
                    }
                    ui.add_space(18.0);
                });
            });
            return;
        }

        let mut update_to_run: Option<ContentUpdateInfo> = None;

        egui::ScrollArea::vertical().show(ui, |ui| {
            for item in filtered {
                let update_info = self
                    .updates
                    .get(&(item.kind, item.filename.clone()))
                    .cloned();
                let is_updating = self
                    .updating_items
                    .contains(&(item.kind, item.filename.clone()));

                theme::term_row(ui, palette, |ui| {
                    ui.set_width(ui.available_width());
                    let content_left_w = (ui.available_width() - 320.0).max(160.0);
                    ui.horizontal(|ui| {
                        // Left: status square + title + filename
                        let dot_col = if item.enabled {
                            palette.focus
                        } else {
                            palette.ink_muted
                        };
                        let (dot_rect, _) =
                            ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                        ui.painter()
                            .rect_filled(dot_rect, egui::CornerRadius::ZERO, dot_col);

                        ui.allocate_ui_with_layout(
                            egui::vec2(content_left_w, 0.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                ui.set_width(content_left_w);
                                ui.horizontal_wrapped(|ui| {
                                    let title = item
                                        .meta
                                        .as_ref()
                                        .and_then(|m| m.title.as_deref())
                                        .unwrap_or(&item.filename);
                                    let mut rt_title =
                                        RichText::new(title).monospace().size(12.5).strong().color(
                                            if item.enabled {
                                                palette.ink
                                            } else {
                                                palette.ink_muted
                                            },
                                        );
                                    if !item.enabled {
                                        rt_title = rt_title.strikethrough();
                                    }
                                    ui.label(rt_title);

                                    // Source badge
                                    let src = item
                                        .meta
                                        .as_ref()
                                        .map(|m| m.source)
                                        .or_else(|| update_info.as_ref().map(|u| u.source));
                                    match src {
                                        Some(ContentSource::Modrinth) => {
                                            theme::term_badge(ui, "MR", palette.mr, palette.mr_bg);
                                        }
                                        Some(ContentSource::CurseForge) => {
                                            theme::term_badge(ui, "CF", palette.cf, palette.cf_bg);
                                        }
                                        Some(ContentSource::GitHub) => {
                                            theme::term_badge(
                                                ui,
                                                "GH",
                                                palette.meta,
                                                palette.meta_bg,
                                            );
                                        }
                                        None => {
                                            theme::term_badge_bordered(
                                                ui,
                                                "LOCAL",
                                                palette.ink_muted,
                                                Color32::TRANSPARENT,
                                                palette.border_hi,
                                            );
                                        }
                                    }

                                    let kind_tag = match item.kind {
                                        ContentKind::Mod => "MOD",
                                        ContentKind::ResourcePack => "RESOURCE",
                                        ContentKind::Shader => "SHADER",
                                        ContentKind::DataPack => "DATAPACK",
                                        ContentKind::Modpack => "PACK",
                                    };
                                    ui.label(
                                        RichText::new(kind_tag)
                                            .monospace()
                                            .size(11.0)
                                            .color(palette.meta),
                                    );
                                });

                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!(
                                            "{} · {}",
                                            item.filename,
                                            format_bytes(item.size_bytes)
                                        ))
                                        .monospace()
                                        .size(11.0)
                                        .color(palette.ink_muted),
                                    )
                                    .truncate(),
                                );
                            },
                        );

                        // Right: Version + Actions
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if theme::term_button(ui, palette, "DEL", ButtonTone::Danger).clicked()
                            {
                                match remove_installed_content(
                                    paths,
                                    &profile.id,
                                    item.kind,
                                    &item.filename,
                                ) {
                                    Ok(()) => {
                                        self.updates.remove(&(item.kind, item.filename.clone()));
                                        self.content_dirty = true;
                                        actions.push(InstanceAction::Toast(
                                            ToastTone::Danger,
                                            format!("Removed {}", item.filename),
                                        ));
                                    }
                                    Err(e) => {
                                        actions.push(InstanceAction::Toast(
                                            ToastTone::Danger,
                                            format!("Remove failed: {e}"),
                                        ));
                                    }
                                }
                            }

                            let toggle_lbl = if item.enabled { "ON" } else { "OFF" };
                            let toggle_tone = if item.enabled {
                                ButtonTone::Focus
                            } else {
                                ButtonTone::Subtle
                            };
                            if theme::term_button(ui, palette, toggle_lbl, toggle_tone).clicked() {
                                if let Err(e) = toggle_installed_content(
                                    paths,
                                    &profile.id,
                                    item.kind,
                                    &item.filename,
                                ) {
                                    actions.push(InstanceAction::Toast(
                                        ToastTone::Danger,
                                        format!("Toggle failed: {e}"),
                                    ));
                                } else {
                                    self.content_dirty = true;
                                    actions.push(InstanceAction::Toast(
                                        ToastTone::Focus,
                                        format!(
                                            "{} {}",
                                            if item.enabled { "Disabled" } else { "Enabled" },
                                            item.filename
                                        ),
                                    ));
                                }
                            }

                            if let Some(u) = &update_info {
                                let lbl = if is_updating { "..." } else { "UPDATE" };
                                if ui
                                    .add_enabled_ui(!is_updating, |ui| {
                                        theme::term_button(ui, palette, lbl, ButtonTone::Warn)
                                    })
                                    .inner
                                    .clicked()
                                {
                                    update_to_run = Some(u.clone());
                                }
                            }

                            // Version display
                            ui.vertical(|ui| {
                                let cur_ver = update_info
                                    .as_ref()
                                    .map(|u| u.current_version.as_str())
                                    .or_else(|| {
                                        item.meta.as_ref().map(|m| m.version_number.as_str())
                                    })
                                    .unwrap_or("local");
                                ui.label(
                                    RichText::new(cur_ver)
                                        .monospace()
                                        .size(11.5)
                                        .color(palette.ink_dim),
                                );
                                if let Some(u) = &update_info {
                                    ui.label(
                                        RichText::new(format!(
                                            "→ {}",
                                            u.latest_version.version_number
                                        ))
                                        .monospace()
                                        .size(11.0)
                                        .strong()
                                        .color(palette.warn),
                                    );
                                } else {
                                    ui.label(
                                        RichText::new("CURRENT")
                                            .monospace()
                                            .size(10.5)
                                            .color(palette.ink_muted),
                                    );
                                }
                            });
                        });
                    });

                    if let Some(prog) = self
                        .update_progress
                        .get(&(item.kind, item.filename.clone()))
                    {
                        ui.add_space(5.0);
                        ui.horizontal(|ui| {
                            let frac = prog.fraction().unwrap_or_else(|| {
                                let t = ui.input(|i| i.time) as f32;
                                0.15 + 0.7 * ((t * 1.4).sin().abs())
                            });
                            theme::term_progress_bar(ui, palette, frac, 150.0);
                            if let Some(f) = prog.fraction() {
                                ui.label(
                                    RichText::new(format!("{:.0}%", (f.clamp(0.0, 1.0)) * 100.0))
                                        .monospace()
                                        .size(11.0)
                                        .strong()
                                        .color(palette.focus),
                                );
                            } else {
                                ui.spinner();
                            }
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format_dl_progress(prog))
                                        .monospace()
                                        .size(11.0)
                                        .color(palette.ink_dim),
                                )
                                .truncate(),
                            );
                        });
                    }
                });
                ui.add_space(4.0);
            }
        });

        if let Some(u) = update_to_run {
            let ctx = ui.ctx().clone();
            self.spawn_update_single(&ctx, app, profile, u, actions);
        }
    }
}
