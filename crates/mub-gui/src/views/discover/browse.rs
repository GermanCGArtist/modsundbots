use eframe::egui::{self, Color32, RichText};
use mub_core::{
    CatalogHit, CatalogSort, ContentKind, ContentSource, ModrinthEnvironment, Profile, SourceFilter,
};

use super::{
    CATALOG_CATEGORIES, LoaderFilter, ModsAction, ModsViewState, hit_icon_key, hit_install_key,
    installed_content_map_for_kind, render_inline_progress,
};
use crate::app::AppCtx;
use crate::widgets::format::format_count;
use crate::widgets::theme::{self, ButtonTone};

impl ModsViewState {
    pub(super) fn ui_discover(
        &mut self,
        ui: &mut egui::Ui,
        app: &AppCtx<'_>,
        selected: &Profile,
        actions: &mut Vec<ModsAction>,
    ) {
        let ctx = &ui.ctx().clone();
        let palette = app.palette;
        let rt = app.rt;
        let paths = app.paths;
        let settings = app.settings;
        let cf_api_key = settings.effective_curseforge_api_key();
        let mut trigger_fetch = false;
        let is_gh_mode = self.source_filter == SourceFilter::GitHub;
        let rail_w = if is_gh_mode { 236.0_f32 } else { 196.0_f32 };
        let avail_h = ui.available_height();
        let installed_map = installed_content_map_for_kind(paths, &selected.id, self.content_kind);

        ui.horizontal_top(|ui| {
            // Left Filter Rail (explicitly bounded vertical column)
            ui.allocate_ui_with_layout(
                egui::vec2(rail_w, avail_h),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    theme::term_surface(ui, palette, |ui| {
                        ui.set_width(ui.available_width());
                        egui::ScrollArea::vertical()
                            .id_salt("discover_filter_rail_scroll")
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());

                                if is_gh_mode {
                                    if self.ui_github_filter_rail(
                                        ui,
                                        palette,
                                        settings,
                                        &installed_map,
                                        actions,
                                    ) {
                                        trigger_fetch = true;
                                    }
                                } else {
                                    theme::section_header(ui, palette, "LOADER", palette.meta);
                                    ui.add_space(4.0);
                                    let prof_lbl = format!("Profile ({})", selected.mod_loader);
                                    let prev_loader = self.loader_filter;
                                    for (lf, lbl) in [
                                        (LoaderFilter::Profile, prof_lbl.as_str()),
                                        (LoaderFilter::Fabric, "Fabric"),
                                        (LoaderFilter::NeoForge, "NeoForge"),
                                        (LoaderFilter::Quilt, "Quilt"),
                                        (LoaderFilter::Forge, "Forge"),
                                        (LoaderFilter::Any, "Any Loader"),
                                    ] {
                                        let active = self.loader_filter == lf;
                                        let prefix = if active { "[×]" } else { "[ ]" };
                                        if theme::term_rail_option(
                                            ui,
                                            palette,
                                            prefix,
                                            lbl,
                                            active,
                                            palette.focus,
                                        )
                                        .clicked()
                                        {
                                            self.loader_filter = lf;
                                        }
                                    }
                                    if self.loader_filter != prev_loader {
                                        self.page = 0;
                                        trigger_fetch = true;
                                    }

                                    ui.add_space(8.0);
                                    theme::term_divider(ui, palette);
                                    theme::section_header(ui, palette, "ENVIRONMENT", palette.meta);
                                    ui.add_space(4.0);
                                    let prev_env = self.environment;
                                    for (env, lbl) in [
                                        (ModrinthEnvironment::Any, "Any"),
                                        (ModrinthEnvironment::Client, "Client-side"),
                                        (ModrinthEnvironment::Server, "Server-side"),
                                    ] {
                                        let active = self.environment == env;
                                        let prefix = if active { "(●)" } else { "( )" };
                                        if theme::term_rail_option(
                                            ui,
                                            palette,
                                            prefix,
                                            lbl,
                                            active,
                                            palette.player,
                                        )
                                        .clicked()
                                        {
                                            self.environment = env;
                                        }
                                    }
                                    if self.environment != prev_env {
                                        self.page = 0;
                                        trigger_fetch = true;
                                    }

                                    ui.add_space(8.0);
                                    theme::term_divider(ui, palette);
                                    theme::section_header(ui, palette, "CATEGORIES", palette.meta);
                                    ui.add_space(4.0);
                                    for (slug, label) in CATALOG_CATEGORIES {
                                        let active = self.selected_categories.contains(*slug);
                                        let prefix = if active { "[×]" } else { "[ ]" };
                                        if theme::term_rail_option(
                                            ui,
                                            palette,
                                            prefix,
                                            label,
                                            active,
                                            palette.focus,
                                        )
                                        .clicked()
                                        {
                                            if active {
                                                self.selected_categories.remove(*slug);
                                            } else {
                                                self.selected_categories
                                                    .insert((*slug).to_string());
                                            }
                                            self.page = 0;
                                            trigger_fetch = true;
                                        }
                                    }

                                    if self.loader_filter != LoaderFilter::Profile
                                        || self.environment != ModrinthEnvironment::Any
                                        || !self.selected_categories.is_empty()
                                    {
                                        ui.add_space(8.0);
                                        if theme::term_button(
                                            ui,
                                            palette,
                                            "RESET FILTERS",
                                            ButtonTone::Secondary,
                                        )
                                        .clicked()
                                        {
                                            self.loader_filter = LoaderFilter::Profile;
                                            self.environment = ModrinthEnvironment::Any;
                                            self.selected_categories.clear();
                                            self.page = 0;
                                            trigger_fetch = true;
                                        }
                                    }
                                }
                            });
                    });
                },
            );

            ui.add_space(10.0);

            // Main Catalog Results Column (explicitly bounded vertical column)
            let main_w = ui.available_width().max(260.0);
            ui.allocate_ui_with_layout(
                egui::vec2(main_w, avail_h),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(main_w);

                    // Search & Sort bar
                    theme::term_surface(ui, palette, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            let search_w = (ui.available_width() - 280.0).max(160.0);
                            let hint = if is_gh_mode {
                                "search GitHub projects or paste owner/repo...".to_string()
                            } else {
                                format!(
                                    "search {} across Modrinth, CurseForge & GitHub...",
                                    self.content_kind.label().to_lowercase()
                                )
                            };
                            let (_, cleared, enter) = theme::term_search_bar(
                                ui,
                                palette,
                                &mut self.query,
                                "/",
                                &hint,
                                search_w,
                            );
                            if cleared {
                                self.page = 0;
                                trigger_fetch = true;
                            }

                            let btn_lbl = if self.loading { "LOADING..." } else { "SEARCH" };
                            let search_clicked = ui
                                .add_enabled_ui(!self.loading, |ui| {
                                    theme::term_button(ui, palette, btn_lbl, ButtonTone::Cta)
                                })
                                .inner
                                .clicked();
                            if search_clicked || enter {
                                self.page = 0;
                                trigger_fetch = true;
                            }

                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let prev_sort = self.sort;
                                    egui::ComboBox::from_id_salt("discover_sort_box")
                                        .width(165.0)
                                        .selected_text(match self.sort {
                                            CatalogSort::Downloads => "SORT: DOWNLOADS",
                                            CatalogSort::Relevance => "SORT: RELEVANCE",
                                            CatalogSort::Updated => "SORT: UPDATED",
                                            CatalogSort::Newest => "SORT: NEWEST",
                                        })
                                        .show_ui(ui, |ui| {
                                            ui.selectable_value(
                                                &mut self.sort,
                                                CatalogSort::Downloads,
                                                "SORT: DOWNLOADS",
                                            );
                                            ui.selectable_value(
                                                &mut self.sort,
                                                CatalogSort::Relevance,
                                                "SORT: RELEVANCE",
                                            );
                                            ui.selectable_value(
                                                &mut self.sort,
                                                CatalogSort::Updated,
                                                "SORT: UPDATED",
                                            );
                                            ui.selectable_value(
                                                &mut self.sort,
                                                CatalogSort::Newest,
                                                "SORT: NEWEST",
                                            );
                                        });
                                    if self.sort != prev_sort {
                                        self.page = 0;
                                        trigger_fetch = true;
                                    }
                                },
                            );
                        });
                    });

                    ui.add_space(6.0);

                    // Filter results for GitHub view (MC mods only / disabled / archived)
                    // and hide disabled GitHub repos in Unified search too.
                    let visible_results: Vec<CatalogHit> = self
                        .results
                        .iter()
                        .filter(|hit| {
                            if let Some(repo) = hit.github_repo.as_deref() {
                                let disabled = settings.is_github_repo_disabled(repo);
                                if is_gh_mode {
                                    if disabled && !self.gh_show_disabled {
                                        return false;
                                    }
                                    if hit.is_archived && !self.gh_show_archived {
                                        return false;
                                    }
                                    if self.gh_only_mc_mods && hit.is_minecraft_mod == Some(false) {
                                        return false;
                                    }
                                } else if disabled {
                                    return false;
                                }
                            }
                            true
                        })
                        .cloned()
                        .collect();

                    // Collect outdated installed GitHub projects for "UPDATE ALL GH"
                    let outdated_gh_hits: Vec<CatalogHit> = if is_gh_mode {
                        visible_results
                            .iter()
                            .filter(|hit| {
                                let Some(repo) = hit.github_repo.as_deref() else {
                                    return false;
                                };
                                if settings.is_github_repo_disabled(repo) || !hit.has_release_asset
                                {
                                    return false;
                                }
                                let Some(inst) = installed_map.get(&repo.to_ascii_lowercase())
                                else {
                                    return false;
                                };
                                hit.latest_version.as_deref().is_some_and(|latest| {
                                    !latest.eq_ignore_ascii_case(&inst.version_number)
                                        && !latest.eq_ignore_ascii_case(&inst.version_id)
                                })
                            })
                            .cloned()
                            .collect()
                    } else {
                        Vec::new()
                    };

                    let mut update_all_gh_clicked = false;

                    // Count + target info bar
                    ui.horizontal(|ui| {
                        let loader_desc = match self.effective_loader(selected) {
                            Some(l) => l.to_string(),
                            None => "ANY LOADER".to_string(),
                        };
                        let count_text = if is_gh_mode {
                            format!(
                                "SHOWING {} OF {} GITHUB PROJECTS · MC {} + {}",
                                visible_results.len(),
                                self.results.len(),
                                selected.mc_version,
                                loader_desc.to_uppercase(),
                            )
                        } else {
                            format!(
                                "SHOWING {} OF {} {} · MC {} + {}",
                                visible_results.len(),
                                format_count(self.total_hits),
                                self.content_kind.label().to_uppercase(),
                                selected.mc_version,
                                loader_desc.to_uppercase(),
                            )
                        };
                        ui.add(
                            egui::Label::new(
                                RichText::new(count_text)
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.ink_muted),
                            )
                            .truncate(),
                        );
                        if self.loading {
                            ui.spinner();
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if is_gh_mode && !outdated_gh_hits.is_empty() {
                                let lbl = format!("[↑] UPDATE ALL GH ({})", outdated_gh_hits.len());
                                if theme::term_button(ui, palette, &lbl, ButtonTone::Warn).clicked()
                                {
                                    update_all_gh_clicked = true;
                                }
                            } else if is_gh_mode {
                                ui.label(
                                    RichText::new("AUTO-DETECTS MC MODS · SAFE UPGRADES")
                                        .monospace()
                                        .size(11.0)
                                        .color(palette.mr),
                                );
                            } else {
                                ui.label(
                                    RichText::new("DEDUPLICATED MR + CF + GH")
                                        .monospace()
                                        .size(11.0)
                                        .color(palette.focus),
                                );
                            }
                        });
                    });

                    ui.add_space(6.0);

                    let mut detail_to_open: Option<CatalogHit> = None;
                    let mut install_target: Option<(CatalogHit, ContentSource)> = None;
                    let mut load_more = false;

                    let scroll_out = egui::ScrollArea::vertical().show(ui, |ui| {
                        for hit in &visible_results {
                            let installed_meta = hit
                                .modrinth_id
                                .as_ref()
                                .and_then(|id| installed_map.get(&id.to_ascii_lowercase()))
                                .or_else(|| {
                                    hit.curseforge_id.and_then(|id| {
                                        installed_map.get(&id.to_string().to_ascii_lowercase())
                                    })
                                })
                                .or_else(|| {
                                    hit.github_repo.as_ref().and_then(|repo| {
                                        installed_map.get(&repo.to_ascii_lowercase())
                                    })
                                });
                            let is_installed = installed_meta.is_some();
                            let gh_has_update = hit.github_repo.is_some()
                                && hit.has_release_asset
                                && installed_meta.is_some_and(|inst| {
                                    hit.latest_version.as_deref().is_some_and(|latest| {
                                        !latest.eq_ignore_ascii_case(&inst.version_number)
                                            && !latest.eq_ignore_ascii_case(&inst.version_id)
                                    })
                                });
                            let gh_disabled = hit
                                .github_repo
                                .as_deref()
                                .is_some_and(|r| settings.is_github_repo_disabled(r));
                            let is_non_mod = hit.is_minecraft_mod == Some(false);

                            theme::term_row(ui, palette, |ui| {
                                let card_w = ui.available_width();
                                ui.set_width(card_w);
                                let icon_w = 48.0_f32;
                                let right_w = if hit.github_repo.is_some() {
                                    268.0_f32
                                } else {
                                    228.0_f32
                                };
                                let mid_w = (card_w - icon_w - right_w - 22.0).max(150.0);

                                ui.horizontal_top(|ui| {
                                    let icon_key = hit_icon_key(hit);
                                    let accent = if hit.sources.contains(&ContentSource::Modrinth) {
                                        palette.mr
                                    } else if hit.sources.contains(&ContentSource::CurseForge) {
                                        palette.cf
                                    } else if hit.is_minecraft_mod == Some(true) {
                                        palette.mr
                                    } else {
                                        palette.ink_muted
                                    };
                                    self.render_icon(
                                        ui, palette, &icon_key, &hit.title, accent, icon_w,
                                    );
                                    ui.add_space(6.0);

                                    ui.allocate_ui_with_layout(
                                        egui::vec2(mid_w, 0.0),
                                        egui::Layout::top_down(egui::Align::Min),
                                        |ui| {
                                            ui.set_width(mid_w);
                                            ui.horizontal_wrapped(|ui| {
                                                let title_col = if gh_disabled || is_non_mod {
                                                    palette.ink_muted
                                                } else {
                                                    palette.ink
                                                };
                                                let mut title_rt = RichText::new(&hit.title)
                                                    .monospace()
                                                    .size(14.0)
                                                    .strong()
                                                    .color(title_col);
                                                if gh_disabled {
                                                    title_rt = title_rt.strikethrough();
                                                }
                                                if ui.link(title_rt).clicked() {
                                                    detail_to_open = Some(hit.clone());
                                                }
                                                if !hit.author.is_empty() {
                                                    ui.label(
                                                        RichText::new(format!("by {}", hit.author))
                                                            .monospace()
                                                            .size(11.0)
                                                            .color(palette.ink_muted),
                                                    );
                                                }
                                                for src in &hit.sources {
                                                    match src {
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
                                                }
                                                if let Some(is_mod) = hit.is_minecraft_mod {
                                                    if is_mod {
                                                        theme::term_badge(
                                                            ui,
                                                            "MC MOD",
                                                            palette.mr,
                                                            palette.mr_bg,
                                                        );
                                                    } else {
                                                        theme::term_badge_bordered(
                                                            ui,
                                                            "NON-MOD",
                                                            palette.ink_muted,
                                                            Color32::TRANSPARENT,
                                                            palette.border_hi,
                                                        );
                                                    }
                                                }
                                                if let Some(lang) = &hit.repo_language {
                                                    theme::term_badge_bordered(
                                                        ui,
                                                        lang,
                                                        palette.ink_dim,
                                                        Color32::TRANSPARENT,
                                                        palette.border,
                                                    );
                                                }
                                                if hit.is_archived {
                                                    theme::term_badge(
                                                        ui,
                                                        "ARCHIVED",
                                                        palette.warn,
                                                        palette.warn_bg,
                                                    );
                                                }
                                                if hit.github_repo.is_some()
                                                    && !hit.has_release_asset
                                                {
                                                    theme::term_badge_bordered(
                                                        ui,
                                                        "NO JAR",
                                                        palette.ink_muted,
                                                        Color32::TRANSPARENT,
                                                        palette.border,
                                                    );
                                                }
                                                if gh_has_update {
                                                    let cur = installed_meta
                                                        .map(|m| m.version_number.as_str())
                                                        .unwrap_or("?");
                                                    let lat = hit
                                                        .latest_version
                                                        .as_deref()
                                                        .unwrap_or("latest");
                                                    theme::term_badge(
                                                        ui,
                                                        &format!("{cur} -> {lat}"),
                                                        palette.warn,
                                                        palette.warn_bg,
                                                    );
                                                } else if is_installed {
                                                    let ver_tag = installed_meta
                                                        .map(|m| {
                                                            format!(
                                                                "INSTALLED · {}",
                                                                m.version_number
                                                            )
                                                        })
                                                        .unwrap_or_else(|| "INSTALLED".to_string());
                                                    theme::term_badge(
                                                        ui,
                                                        &ver_tag,
                                                        palette.focus,
                                                        palette.focus_bg,
                                                    );
                                                } else if let Some(lat) = &hit.latest_version {
                                                    theme::term_badge(
                                                        ui,
                                                        &format!("LATEST {lat}"),
                                                        palette.meta,
                                                        palette.meta_bg,
                                                    );
                                                }
                                            });

                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&hit.description)
                                                        .monospace()
                                                        .size(11.5)
                                                        .color(if is_non_mod || gh_disabled {
                                                            palette.ink_muted
                                                        } else {
                                                            palette.ink_dim
                                                        }),
                                                )
                                                .wrap(),
                                            );

                                            ui.add_space(3.0);
                                            ui.horizontal_wrapped(|ui| {
                                                for cat in hit.categories.iter().take(4) {
                                                    theme::term_badge_bordered(
                                                        ui,
                                                        &format!("#{cat}"),
                                                        palette.meta,
                                                        Color32::TRANSPARENT,
                                                        palette.border,
                                                    );
                                                }
                                            });
                                        },
                                    );

                                    ui.add_space(6.0);

                                    ui.allocate_ui_with_layout(
                                        egui::vec2(right_w, 0.0),
                                        egui::Layout::top_down(egui::Align::Max),
                                        |ui| {
                                            ui.set_width(right_w);

                                            // Single right-aligned stats LayoutJob: `↓ X · ★ Y`
                                            let mut stats_job = egui::text::LayoutJob {
                                                halign: egui::Align::Max,
                                                ..Default::default()
                                            };
                                            stats_job.append(
                                                &format!("↓ {}", format_count(hit.downloads)),
                                                0.0,
                                                egui::TextFormat {
                                                    font_id: egui::FontId::monospace(11.5),
                                                    color: palette.ink,
                                                    ..Default::default()
                                                },
                                            );
                                            stats_job.append(
                                                " · ",
                                                0.0,
                                                egui::TextFormat {
                                                    font_id: egui::FontId::monospace(11.5),
                                                    color: palette.ink_muted,
                                                    ..Default::default()
                                                },
                                            );
                                            stats_job.append(
                                                &format!("★ {}", format_count(hit.follows)),
                                                0.0,
                                                egui::TextFormat {
                                                    font_id: egui::FontId::monospace(11.5),
                                                    color: palette.warn,
                                                    ..Default::default()
                                                },
                                            );
                                            ui.label(stats_job);

                                            ui.add_space(6.0);

                                            let has_mr = hit.modrinth_id.is_some();
                                            let has_cf =
                                                hit.curseforge_id.is_some() && cf_api_key.is_some();
                                            let has_gh = hit.github_repo.is_some();
                                            let compact = has_mr && has_cf;

                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if has_gh {
                                                        let ikey = hit_install_key(
                                                            hit,
                                                            ContentSource::GitHub,
                                                        );
                                                        let busy =
                                                            self.installing_keys.contains(&ikey);
                                                        let (lbl, tone) = if busy {
                                                            ("...", ButtonTone::Warn)
                                                        } else if gh_has_update {
                                                            ("[↑] UPDATE", ButtonTone::Warn)
                                                        } else if is_installed {
                                                            ("[↻] REINSTALL", ButtonTone::Secondary)
                                                        } else if hit.kind == ContentKind::Modpack {
                                                            ("[+] GH PACK", ButtonTone::GitHub)
                                                        } else {
                                                            ("[↓] GH INSTALL", ButtonTone::GitHub)
                                                        };
                                                        let can_install = !busy
                                                            && (hit.has_release_asset
                                                                || hit.latest_version.is_none());
                                                        if ui
                                                            .add_enabled_ui(can_install, |ui| {
                                                                theme::term_button(
                                                                    ui, palette, lbl, tone,
                                                                )
                                                            })
                                                            .inner
                                                            .clicked()
                                                        {
                                                            install_target = Some((
                                                                hit.clone(),
                                                                ContentSource::GitHub,
                                                            ));
                                                        }

                                                        if let Some(repo) =
                                                            hit.github_repo.as_deref()
                                                        {
                                                            let t_lbl = if gh_disabled {
                                                                "OFF"
                                                            } else {
                                                                "ON"
                                                            };
                                                            let t_tone = if gh_disabled {
                                                                ButtonTone::Subtle
                                                            } else {
                                                                ButtonTone::Focus
                                                            };
                                                            if theme::term_button(
                                                                ui, palette, t_lbl, t_tone,
                                                            )
                                                            .clicked()
                                                            {
                                                                actions.push(
                                                                    ModsAction::ToggleGitHubRepo {
                                                                        repo: repo.to_string(),
                                                                        enabled: gh_disabled,
                                                                    },
                                                                );
                                                            }
                                                        }
                                                    }
                                                    if has_cf {
                                                        let ikey = hit_install_key(
                                                            hit,
                                                            ContentSource::CurseForge,
                                                        );
                                                        let busy =
                                                            self.installing_keys.contains(&ikey);
                                                        let lbl = if busy {
                                                            "..."
                                                        } else if hit.kind == ContentKind::Modpack {
                                                            if compact {
                                                                "[+] CF"
                                                            } else {
                                                                "[+] CF PACK"
                                                            }
                                                        } else if compact {
                                                            "[↓] CF"
                                                        } else {
                                                            "[↓] CF INSTALL"
                                                        };
                                                        if ui
                                                            .add_enabled_ui(!busy, |ui| {
                                                                theme::term_button(
                                                                    ui,
                                                                    palette,
                                                                    lbl,
                                                                    ButtonTone::CurseForge,
                                                                )
                                                            })
                                                            .inner
                                                            .clicked()
                                                        {
                                                            install_target = Some((
                                                                hit.clone(),
                                                                ContentSource::CurseForge,
                                                            ));
                                                        }
                                                    }

                                                    if has_mr {
                                                        let ikey = hit_install_key(
                                                            hit,
                                                            ContentSource::Modrinth,
                                                        );
                                                        let busy =
                                                            self.installing_keys.contains(&ikey);
                                                        let lbl = if busy {
                                                            "..."
                                                        } else if hit.kind == ContentKind::Modpack {
                                                            if compact {
                                                                "[+] MR"
                                                            } else {
                                                                "[+] MR PACK"
                                                            }
                                                        } else if compact {
                                                            "[↓] MR"
                                                        } else {
                                                            "[↓] MR INSTALL"
                                                        };
                                                        if ui
                                                            .add_enabled_ui(!busy, |ui| {
                                                                theme::term_button(
                                                                    ui,
                                                                    palette,
                                                                    lbl,
                                                                    ButtonTone::Modrinth,
                                                                )
                                                            })
                                                            .inner
                                                            .clicked()
                                                        {
                                                            install_target = Some((
                                                                hit.clone(),
                                                                ContentSource::Modrinth,
                                                            ));
                                                        }
                                                    }

                                                    if theme::term_button(
                                                        ui,
                                                        palette,
                                                        "INSPECT",
                                                        ButtonTone::Secondary,
                                                    )
                                                    .clicked()
                                                    {
                                                        detail_to_open = Some(hit.clone());
                                                    }
                                                },
                                            );
                                        },
                                    );
                                });

                                // Inline download / update progress bar right inside the project card
                                let active_prog = hit.sources.iter().find_map(|s| {
                                    let k = hit_install_key(hit, *s);
                                    self.install_progress.get(&k)
                                });
                                if let Some(prog) = active_prog {
                                    ui.add_space(6.0);
                                    render_inline_progress(ui, palette, prog);
                                }
                            });
                            ui.add_space(5.0);
                        }

                        if !self.loading && self.results.len() < self.total_hits as usize {
                            ui.horizontal(|ui| {
                                if theme::term_button(
                                    ui,
                                    palette,
                                    "LOAD MORE",
                                    ButtonTone::Secondary,
                                )
                                .clicked()
                                {
                                    load_more = true;
                                }
                            });
                        } else if self.loading && !self.results.is_empty() {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(
                                    RichText::new("Loading more results...")
                                        .monospace()
                                        .color(palette.ink_muted),
                                );
                            });
                        }
                    });

                    // Infinite scroll near bottom
                    if !self.loading
                        && self.results.len() < self.total_hits as usize
                        && scroll_out.content_size.y > 0.0
                        && (scroll_out.state.offset.y + scroll_out.inner_rect.height() + 240.0)
                            >= scroll_out.content_size.y
                    {
                        load_more = true;
                    }

                    if let Some(hit) = detail_to_open {
                        self.open_project_detail(rt, ctx, settings, &hit, selected);
                    }
                    if update_all_gh_clicked {
                        for hit in outdated_gh_hits {
                            self.install_from_hit(
                                ctx,
                                app,
                                selected,
                                &hit,
                                ContentSource::GitHub,
                                actions,
                            );
                        }
                    }
                    if let Some((hit, src)) = install_target {
                        self.install_from_hit(ctx, app, selected, &hit, src, actions);
                    }
                    if load_more && !self.loading {
                        self.page += 1;
                        self.fetch_catalog(rt, ctx, settings, selected, true);
                    }
                },
            );
        });

        if trigger_fetch
            && !self.loading
            && !(self.source_filter == SourceFilter::CurseForge && cf_api_key.is_none())
        {
            self.fetch_catalog(rt, ctx, settings, selected, false);
        }
    }
}
