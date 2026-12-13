use std::collections::HashSet;

use eframe::egui::{
    self, Align2, Color32, CornerRadius, Id, Margin, Order, RichText, Sense, Stroke,
};
use mub_core::{CatalogDetail, CatalogVersion, ContentKind, ContentSource, Profile, SourceFilter};

use super::{
    DetailTab, ModsAction, ModsViewState, VersionChannelFilter, detail_icon_key,
    installed_content_map_for_kind, render_inline_progress,
};
use crate::app::AppCtx;
use crate::widgets::format::format_count;
use crate::widgets::markdown::render_markdown_cached;
use crate::widgets::theme::{self, ButtonTone};

impl ModsViewState {
    pub(super) fn ui_project_detail(
        &mut self,
        ui: &mut egui::Ui,
        app: &AppCtx<'_>,
        selected: &Profile,
        detail: &CatalogDetail,
        actions: &mut Vec<ModsAction>,
    ) {
        let ctx = &ui.ctx().clone();
        let palette = app.palette;
        let paths = app.paths;
        ui.horizontal(|ui| {
            if theme::term_button(ui, palette, "<- BACK TO CATALOG", ButtonTone::Secondary)
                .clicked()
            {
                self.active_detail = None;
                self.lightbox = None;
                return;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                for src in detail.sources.iter().rev() {
                    match src {
                        ContentSource::Modrinth => {
                            theme::term_badge(ui, "MR", palette.mr, palette.mr_bg);
                        }
                        ContentSource::CurseForge => {
                            theme::term_badge(ui, "CF", palette.cf, palette.cf_bg);
                        }
                        ContentSource::GitHub => {
                            theme::term_badge(ui, "GH", palette.meta, palette.meta_bg);
                        }
                    }
                }
                ui.label(
                    RichText::new("SOURCES:")
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
            });
        });
        ui.add_space(8.0);

        let installed_map = installed_content_map_for_kind(paths, &selected.id, detail.kind);
        let installed_meta = detail
            .modrinth_id
            .as_ref()
            .and_then(|id| installed_map.get(&id.to_ascii_lowercase()))
            .or_else(|| {
                detail
                    .curseforge_id
                    .and_then(|id| installed_map.get(&id.to_string().to_ascii_lowercase()))
            })
            .or_else(|| {
                detail
                    .github_repo
                    .as_ref()
                    .and_then(|repo| installed_map.get(&repo.to_ascii_lowercase()))
            });
        let is_installed = installed_meta.is_some();

        // Hero Header
        let mut version_to_install: Option<CatalogVersion> = None;
        theme::term_raised(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            let detail_right_w = 230.0_f32;
            let detail_mid_w = (ui.available_width() - 64.0 - detail_right_w - 24.0).max(180.0);

            ui.horizontal_top(|ui| {
                let icon_key = detail_icon_key(detail);
                let accent = if detail.sources.contains(&ContentSource::Modrinth) {
                    palette.mr
                } else if detail.sources.contains(&ContentSource::CurseForge) {
                    palette.cf
                } else {
                    palette.meta
                };
                self.render_icon(ui, palette, &icon_key, &detail.title, accent, 64.0);
                ui.add_space(10.0);

                ui.allocate_ui_with_layout(
                    egui::vec2(detail_mid_w, 0.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(detail_mid_w);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(&detail.title)
                                    .monospace()
                                    .size(17.0)
                                    .strong()
                                    .color(palette.ink),
                            );
                            if !detail.author.is_empty() {
                                ui.label(
                                    RichText::new(format!("by {}", detail.author))
                                        .monospace()
                                        .size(11.5)
                                        .color(palette.ink_muted),
                                );
                            }
                            if is_installed {
                                theme::term_badge(ui, "INSTALLED", palette.focus, palette.focus_bg);
                            }
                        });
                        ui.add(
                            egui::Label::new(
                                RichText::new(&detail.description)
                                    .monospace()
                                    .size(12.0)
                                    .color(palette.ink_dim),
                            )
                            .wrap(),
                        );
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(format!("↓ {}", format_count(detail.downloads)))
                                    .monospace()
                                    .size(11.5)
                                    .strong()
                                    .color(palette.ink),
                            );
                            ui.label(
                                RichText::new(format!("★ {}", format_count(detail.follows)))
                                    .monospace()
                                    .size(11.5)
                                    .color(palette.warn),
                            );
                            if let Some(lic) = &detail.license {
                                ui.label(
                                    RichText::new(format!("LICENSE: {lic}"))
                                        .monospace()
                                        .size(11.5)
                                        .color(palette.meta),
                                );
                            }
                        });
                    },
                );

                ui.add_space(8.0);

                ui.allocate_ui_with_layout(
                    egui::vec2(detail_right_w, 0.0),
                    egui::Layout::top_down(egui::Align::Max),
                    |ui| {
                        ui.set_width(detail_right_w);
                        if let Some(latest_mr) = self.mr_versions.first() {
                            let key = format!("ver_{}_{}", latest_mr.source, latest_mr.id);
                            let busy = self.installing_keys.contains(&key);
                            let lbl = if busy {
                                "INSTALLING MR...".to_string()
                            } else if detail.kind == ContentKind::Modpack {
                                format!("[+] PACK MR ({})", latest_mr.version_number)
                            } else {
                                format!("[↓] INSTALL MR ({})", latest_mr.version_number)
                            };
                            if ui
                                .add_enabled_ui(!busy, |ui| {
                                    theme::term_button(ui, palette, &lbl, ButtonTone::Modrinth)
                                })
                                .inner
                                .clicked()
                            {
                                version_to_install = Some(latest_mr.clone());
                            }
                        }
                        if let Some(latest_cf) = self.cf_versions.first() {
                            let key = format!("ver_{}_{}", latest_cf.source, latest_cf.id);
                            let busy = self.installing_keys.contains(&key);
                            let lbl = if busy {
                                "INSTALLING CF...".to_string()
                            } else if detail.kind == ContentKind::Modpack {
                                format!("[+] PACK CF ({})", latest_cf.version_number)
                            } else {
                                format!("[↓] INSTALL CF ({})", latest_cf.version_number)
                            };
                            if ui
                                .add_enabled_ui(!busy, |ui| {
                                    theme::term_button(ui, palette, &lbl, ButtonTone::CurseForge)
                                })
                                .inner
                                .clicked()
                            {
                                version_to_install = Some(latest_cf.clone());
                            }
                        }
                        if let Some(latest_gh) = self.gh_versions.first() {
                            let key = format!("ver_{}_{}", latest_gh.source, latest_gh.id);
                            let busy = self.installing_keys.contains(&key);
                            let has_update = installed_meta.is_some_and(|m| {
                                !latest_gh
                                    .version_number
                                    .eq_ignore_ascii_case(&m.version_number)
                                    && !latest_gh.id.eq_ignore_ascii_case(&m.version_id)
                            });
                            let (lbl, tone) = if busy {
                                ("UPDATING GH...".to_string(), ButtonTone::Warn)
                            } else if has_update {
                                (
                                    format!("[↑] UPDATE GH ({})", latest_gh.version_number),
                                    ButtonTone::Warn,
                                )
                            } else if detail.kind == ContentKind::Modpack {
                                (
                                    format!("[+] PACK GH ({})", latest_gh.version_number),
                                    ButtonTone::GitHub,
                                )
                            } else {
                                (
                                    format!("[↓] INSTALL GH ({})", latest_gh.version_number),
                                    ButtonTone::GitHub,
                                )
                            };
                            if ui
                                .add_enabled_ui(!busy, |ui| {
                                    theme::term_button(ui, palette, &lbl, tone)
                                })
                                .inner
                                .clicked()
                            {
                                version_to_install = Some(latest_gh.clone());
                            }
                        }
                    },
                );
            });

            // Show inline download progress bar in the project detail hero if installing/updating
            let detail_prog = self
                .gh_versions
                .iter()
                .chain(self.mr_versions.iter())
                .chain(self.cf_versions.iter())
                .find_map(|v| {
                    let k = format!("ver_{}_{}", v.source, v.id);
                    self.install_progress.get(&k)
                });
            if let Some(prog) = detail_prog {
                ui.add_space(6.0);
                render_inline_progress(ui, palette, prog);
            }
        });

        ui.add_space(8.0);

        // Detail sub-tabs
        let total_vers = self.mr_versions.len() + self.cf_versions.len() + self.gh_versions.len();
        let vers_lbl = format!("VERSIONS & CHANGELOG ({total_vers})");
        ui.horizontal(|ui| {
            if theme::term_tab(
                ui,
                palette,
                "OVERVIEW",
                self.detail_tab == DetailTab::Overview,
            )
            .clicked()
            {
                self.detail_tab = DetailTab::Overview;
            }
            if theme::term_tab(
                ui,
                palette,
                &vers_lbl,
                self.detail_tab == DetailTab::Versions,
            )
            .clicked()
            {
                self.detail_tab = DetailTab::Versions;
            }
            if theme::term_tab(
                ui,
                palette,
                "DEPENDENCIES",
                self.detail_tab == DetailTab::Dependencies,
            )
            .clicked()
            {
                self.detail_tab = DetailTab::Dependencies;
            }
        });
        theme::term_divider(ui, palette);

        match self.detail_tab {
            DetailTab::Overview => {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    // Links row
                    let has_links = detail.source_url.is_some()
                        || detail.discord_url.is_some()
                        || detail.wiki_url.is_some()
                        || detail.issues_url.is_some()
                        || detail.website_url.is_some();
                    if has_links {
                        ui.horizontal_wrapped(|ui| {
                            if let Some(u) = &detail.source_url {
                                ui.hyperlink_to(
                                    RichText::new("[SOURCE]").monospace().color(palette.player),
                                    u,
                                );
                            }
                            if let Some(u) = &detail.discord_url {
                                ui.hyperlink_to(
                                    RichText::new("[DISCORD]").monospace().color(palette.focus),
                                    u,
                                );
                            }
                            if let Some(u) = &detail.wiki_url {
                                ui.hyperlink_to(
                                    RichText::new("[WIKI]").monospace().color(palette.meta),
                                    u,
                                );
                            }
                            if let Some(u) = &detail.issues_url {
                                ui.hyperlink_to(
                                    RichText::new("[ISSUES]").monospace().color(palette.warn),
                                    u,
                                );
                            }
                            if let Some(u) = &detail.website_url {
                                ui.hyperlink_to(
                                    RichText::new("[WEBSITE]")
                                        .monospace()
                                        .color(palette.ink_dim),
                                    u,
                                );
                            }
                        });
                        ui.add_space(8.0);
                    }

                    // Gallery with click-to-enlarge lightbox
                    if !detail.gallery.is_empty() {
                        theme::section_header(
                            ui,
                            palette,
                            "GALLERY (CLICK TO ENLARGE)",
                            palette.focus,
                        );
                        ui.add_space(4.0);
                        egui::ScrollArea::horizontal().show(ui, |ui| {
                            ui.horizontal(|ui| {
                                for (idx, item) in detail.gallery.iter().take(8).enumerate() {
                                    let key = format!("gallery_{}_{idx}", detail.slug);
                                    theme::term_surface(ui, palette, |ui| {
                                        if let Some(tex) = self.textures.get(&key) {
                                            let img_resp = ui.add(
                                                egui::Image::new(tex)
                                                    .fit_to_exact_size(egui::vec2(240.0, 140.0))
                                                    .sense(Sense::click()),
                                            );
                                            if img_resp.clicked() {
                                                let caption = item
                                                    .title
                                                    .clone()
                                                    .or_else(|| item.description.clone())
                                                    .unwrap_or_else(|| {
                                                        format!(
                                                            "{} — Screenshot #{}",
                                                            detail.title,
                                                            idx + 1
                                                        )
                                                    });
                                                self.lightbox = Some((key.clone(), caption));
                                            }
                                        } else {
                                            ui.allocate_ui(egui::vec2(240.0, 140.0), |ui| {
                                                ui.centered_and_justified(|ui| {
                                                    ui.spinner();
                                                });
                                            });
                                        }
                                        if let Some(t) = &item.title {
                                            ui.add_space(3.0);
                                            ui.label(
                                                RichText::new(t)
                                                    .monospace()
                                                    .size(11.0)
                                                    .color(palette.ink_dim),
                                            );
                                        }
                                    });
                                }
                            });
                        });
                        ui.add_space(10.0);
                    }

                    // Rendered body
                    theme::term_surface(ui, palette, |ui| {
                        ui.set_width(ui.available_width());
                        theme::section_header(ui, palette, "DESCRIPTION", palette.meta);
                        ui.add_space(6.0);
                        render_markdown_cached(&mut self.md_cache, ui, palette, &detail.body);
                    });
                });
            }
            DetailTab::Versions => {
                // Channel filter + Source filter
                ui.horizontal(|ui| {
                    for (ch, lbl, tone) in [
                        (VersionChannelFilter::All, "ALL", ButtonTone::Focus),
                        (
                            VersionChannelFilter::Release,
                            "RELEASE",
                            ButtonTone::Modrinth,
                        ),
                        (VersionChannelFilter::Beta, "BETA", ButtonTone::Warn),
                        (VersionChannelFilter::Alpha, "ALPHA", ButtonTone::Danger),
                    ] {
                        let active = self.channel_filter == ch;
                        if theme::term_button(
                            ui,
                            palette,
                            lbl,
                            if active { tone } else { ButtonTone::Subtle },
                        )
                        .clicked()
                        {
                            self.channel_filter = ch;
                        }
                    }

                    if !self.mr_versions.is_empty() && !self.cf_versions.is_empty() {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            for (sf, lbl, tone) in [
                                (SourceFilter::CurseForge, "CF ONLY", ButtonTone::CurseForge),
                                (SourceFilter::Modrinth, "MR ONLY", ButtonTone::Modrinth),
                                (SourceFilter::All, "BOTH", ButtonTone::Focus),
                            ] {
                                let active = self.detail_source_filter == sf;
                                if theme::term_button(
                                    ui,
                                    palette,
                                    lbl,
                                    if active { tone } else { ButtonTone::Subtle },
                                )
                                .clicked()
                                {
                                    self.detail_source_filter = sf;
                                }
                            }
                        });
                    }
                });
                ui.add_space(6.0);

                let mut combined: Vec<&CatalogVersion> = Vec::new();
                if self.detail_source_filter != SourceFilter::CurseForge
                    && self.detail_source_filter != SourceFilter::GitHub
                {
                    combined.extend(self.mr_versions.iter());
                }
                if self.detail_source_filter != SourceFilter::Modrinth
                    && self.detail_source_filter != SourceFilter::GitHub
                {
                    combined.extend(self.cf_versions.iter());
                }
                if self.detail_source_filter == SourceFilter::All
                    || self.detail_source_filter == SourceFilter::GitHub
                {
                    combined.extend(self.gh_versions.iter());
                }
                combined.sort_by(|a, b| b.date_published.cmp(&a.date_published));

                let filtered: Vec<&CatalogVersion> = combined
                    .into_iter()
                    .filter(|v| match self.channel_filter {
                        VersionChannelFilter::All => true,
                        VersionChannelFilter::Release => {
                            v.version_type.eq_ignore_ascii_case("release")
                        }
                        VersionChannelFilter::Beta => v.version_type.eq_ignore_ascii_case("beta"),
                        VersionChannelFilter::Alpha => v.version_type.eq_ignore_ascii_case("alpha"),
                    })
                    .collect();

                if filtered.is_empty() {
                    theme::term_surface(ui, palette, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new(format!(
                                "No matching versions for MC {} ({}).",
                                selected.mc_version, selected.mod_loader
                            ))
                            .monospace()
                            .color(palette.ink_muted),
                        );
                    });
                } else {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        for ver in filtered {
                            theme::term_row(ui, palette, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal_top(|ui| {
                                    ui.vertical(|ui| {
                                        ui.set_max_width((ui.available_width() - 140.0).max(180.0));
                                        ui.horizontal_wrapped(|ui| {
                                            ui.label(
                                                RichText::new(&ver.version_number)
                                                    .monospace()
                                                    .strong()
                                                    .size(12.5)
                                                    .color(palette.ink),
                                            );
                                            match ver.source {
                                                ContentSource::Modrinth => {
                                                    theme::term_badge(
                                                        ui,
                                                        "MR",
                                                        palette.mr,
                                                        palette.mr_bg,
                                                    );
                                                }
                                                ContentSource::CurseForge => {
                                                    theme::term_badge(
                                                        ui,
                                                        "CF",
                                                        palette.cf,
                                                        palette.cf_bg,
                                                    );
                                                }
                                                ContentSource::GitHub => {
                                                    theme::term_badge(
                                                        ui,
                                                        "GH",
                                                        palette.meta,
                                                        palette.meta_bg,
                                                    );
                                                }
                                            }
                                            let (ch_fg, ch_bg) =
                                                match ver.version_type.to_lowercase().as_str() {
                                                    "release" => (palette.mr, palette.mr_bg),
                                                    "beta" => (palette.warn, palette.warn_bg),
                                                    _ => (palette.danger, palette.danger_bg),
                                                };
                                            theme::term_badge(
                                                ui,
                                                &ver.version_type.to_uppercase(),
                                                ch_fg,
                                                ch_bg,
                                            );
                                            let date_short = ver
                                                .date_published
                                                .get(..10)
                                                .unwrap_or(&ver.date_published);
                                            ui.label(
                                                RichText::new(date_short)
                                                    .monospace()
                                                    .size(11.0)
                                                    .color(palette.meta),
                                            );
                                        });
                                        ui.label(
                                            RichText::new(format!(
                                                "{} · MC: {} · Loaders: {}",
                                                ver.name,
                                                ver.game_versions.join(", "),
                                                if ver.loaders.is_empty() {
                                                    "any".to_string()
                                                } else {
                                                    ver.loaders.join(", ")
                                                }
                                            ))
                                            .monospace()
                                            .size(11.0)
                                            .color(palette.ink_muted),
                                        );
                                        if let Some(cl) = ver
                                            .changelog
                                            .as_deref()
                                            .filter(|c| !c.trim().is_empty())
                                        {
                                            let preview: String =
                                                cl.trim().chars().take(240).collect();
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(preview)
                                                        .monospace()
                                                        .size(11.0)
                                                        .color(palette.ink_dim),
                                                )
                                                .wrap(),
                                            );
                                        }
                                    });

                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            let key = format!("ver_{}_{}", ver.source, ver.id);
                                            let busy = self.installing_keys.contains(&key);
                                            let lbl = if busy { "..." } else { "[↓] INSTALL" };
                                            if ui
                                                .add_enabled_ui(!busy, |ui| {
                                                    theme::term_button(
                                                        ui,
                                                        palette,
                                                        lbl,
                                                        ButtonTone::Cta,
                                                    )
                                                })
                                                .inner
                                                .clicked()
                                            {
                                                version_to_install = Some(ver.clone());
                                            }
                                        },
                                    );
                                });
                            });
                            ui.add_space(4.0);
                        }
                    });
                }
            }
            DetailTab::Dependencies => {
                theme::term_surface(ui, palette, |ui| {
                    ui.set_width(ui.available_width());
                    theme::section_header(
                        ui,
                        palette,
                        &format!("AUTO-RESOLVED DEPENDENCIES FOR MC {}", selected.mc_version),
                        palette.meta,
                    );
                    ui.add_space(6.0);

                    let mut seen = HashSet::new();
                    let mut deps = Vec::new();
                    for v in self
                        .mr_versions
                        .first()
                        .into_iter()
                        .chain(self.cf_versions.first())
                    {
                        for d in &v.dependencies {
                            let id_key = d
                                .project_id
                                .clone()
                                .or_else(|| d.version_id.clone())
                                .unwrap_or_default();
                            if seen.insert((d.source, id_key.clone())) {
                                deps.push((d.clone(), id_key));
                            }
                        }
                    }

                    if deps.is_empty() {
                        ui.label(
                            RichText::new(
                                "✓ Zero dependencies declared for the latest compatible version.",
                            )
                            .monospace()
                            .size(12.0)
                            .color(palette.mr),
                        );
                    } else {
                        for (dep, id_key) in deps {
                            let resolved_name = dep
                                .project_id
                                .as_ref()
                                .and_then(|pid| self.dep_names.get(&(dep.source, pid.clone())))
                                .cloned()
                                .unwrap_or_else(|| id_key.clone());

                            theme::term_row(ui, palette, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(&resolved_name)
                                            .monospace()
                                            .strong()
                                            .size(12.5)
                                            .color(palette.ink),
                                    );
                                    if resolved_name != id_key {
                                        ui.label(
                                            RichText::new(format!("({id_key})"))
                                                .monospace()
                                                .size(11.0)
                                                .color(palette.ink_muted),
                                        );
                                    }
                                    match dep.source {
                                        ContentSource::Modrinth => {
                                            theme::term_badge(ui, "MR", palette.mr, palette.mr_bg);
                                        }
                                        ContentSource::CurseForge => {
                                            theme::term_badge(ui, "CF", palette.cf, palette.cf_bg);
                                        }
                                        ContentSource::GitHub => {
                                            theme::term_badge(
                                                ui,
                                                "GH",
                                                palette.meta,
                                                palette.meta_bg,
                                            );
                                        }
                                    }
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if dep.required {
                                                theme::term_badge(
                                                    ui,
                                                    "REQUIRED",
                                                    palette.warn,
                                                    palette.warn_bg,
                                                );
                                            } else {
                                                theme::term_badge(
                                                    ui,
                                                    "OPTIONAL",
                                                    palette.player,
                                                    palette.player_bg,
                                                );
                                            }
                                        },
                                    );
                                });
                            });
                            ui.add_space(4.0);
                        }
                    }
                });
            }
        }

        if let Some(ver) = version_to_install {
            self.install_version(
                ctx,
                app,
                selected,
                (detail.kind, &ver, &detail.title),
                actions,
            );
        }

        // Gallery Lightbox Modal
        if let Some((tex_key, caption)) = self.lightbox.clone() {
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.lightbox = None;
            } else {
                let screen = ctx.screen_rect();
                egui::Area::new(Id::new("discover_gallery_lightbox"))
                    .order(Order::Foreground)
                    .anchor(Align2::CENTER_CENTER, egui::Vec2::ZERO)
                    .show(ctx, |ui| {
                        ui.painter().rect_filled(
                            screen,
                            CornerRadius::ZERO,
                            Color32::from_rgba_unmultiplied(0, 0, 0, 170),
                        );

                        let max_w = (screen.width() * 0.82).min(960.0);
                        let max_h = (screen.height() * 0.78).min(640.0);
                        egui::Frame::new()
                            .fill(palette.raised)
                            .stroke(Stroke::new(1.0_f32, palette.border_hi))
                            .corner_radius(CornerRadius::ZERO)
                            .inner_margin(Margin::same(12))
                            .show(ui, |ui| {
                                ui.set_max_width(max_w);
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(&caption)
                                            .monospace()
                                            .strong()
                                            .size(12.5)
                                            .color(palette.ink),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if theme::term_button(
                                                ui,
                                                palette,
                                                "CLOSE [ESC]",
                                                ButtonTone::Secondary,
                                            )
                                            .clicked()
                                            {
                                                self.lightbox = None;
                                            }
                                        },
                                    );
                                });
                                ui.add_space(8.0);
                                if let Some(tex) = self.textures.get(&tex_key) {
                                    ui.add(
                                        egui::Image::new(tex).fit_to_exact_size(egui::vec2(
                                            max_w - 24.0,
                                            max_h - 60.0,
                                        )),
                                    );
                                }
                            });
                    });
            }
        }
    }
}
