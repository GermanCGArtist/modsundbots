use std::collections::HashMap;

use eframe::egui::{self, RichText};
use mub_core::{InstalledContentMeta, LauncherSettings, parse_repo_spec};

use super::{ModsAction, ModsViewState};
use crate::app::ToastTone;
use crate::widgets::theme::{self, ButtonTone, Palette};

impl ModsViewState {
    pub(super) fn ui_github_filter_rail(
        &mut self,
        ui: &mut egui::Ui,
        palette: &Palette,
        settings: &LauncherSettings,
        installed_map: &HashMap<String, InstalledContentMeta>,
        actions: &mut Vec<ModsAction>,
    ) -> bool {
        let mut trigger_fetch = false;
        let mc_mod_count = self
            .results
            .iter()
            .filter(|h| h.is_minecraft_mod == Some(true))
            .count();
        let non_mod_count = self
            .results
            .iter()
            .filter(|h| h.is_minecraft_mod == Some(false))
            .count();
        let disabled_count = self
            .results
            .iter()
            .filter(|h| {
                h.github_repo
                    .as_deref()
                    .is_some_and(|r| settings.is_github_repo_disabled(r))
            })
            .count();
        let archived_count = self.results.iter().filter(|h| h.is_archived).count();

        theme::section_header(ui, palette, "GITHUB FILTER", palette.mr);
        ui.add_space(4.0);
        let only_lbl = format!("MC Mods Only ({mc_mod_count})");
        if theme::term_rail_option(
            ui,
            palette,
            if self.gh_only_mc_mods { "[×]" } else { "[ ]" },
            &only_lbl,
            self.gh_only_mc_mods,
            palette.mr,
        )
        .clicked()
        {
            self.gh_only_mc_mods = !self.gh_only_mc_mods;
        }
        let non_lbl = format!("Non-Mods: {non_mod_count}");
        if theme::term_rail_option(
            ui,
            palette,
            if !self.gh_only_mc_mods { "[×]" } else { "[ ]" },
            &non_lbl,
            !self.gh_only_mc_mods,
            palette.ink_muted,
        )
        .clicked()
        {
            self.gh_only_mc_mods = !self.gh_only_mc_mods;
        }
        let dis_lbl = format!("Show Disabled ({disabled_count})");
        if theme::term_rail_option(
            ui,
            palette,
            if self.gh_show_disabled { "[×]" } else { "[ ]" },
            &dis_lbl,
            self.gh_show_disabled,
            palette.warn,
        )
        .clicked()
        {
            self.gh_show_disabled = !self.gh_show_disabled;
        }
        let arch_lbl = format!("Show Archived ({archived_count})");
        if theme::term_rail_option(
            ui,
            palette,
            if self.gh_show_archived { "[×]" } else { "[ ]" },
            &arch_lbl,
            self.gh_show_archived,
            palette.meta,
        )
        .clicked()
        {
            self.gh_show_archived = !self.gh_show_archived;
        }

        ui.add_space(8.0);
        theme::term_divider(ui, palette);
        theme::section_header(ui, palette, "PROJECTS (ON / OFF)", palette.focus);
        ui.add_space(4.0);

        if self.results.is_empty() && !self.loading {
            ui.label(
                RichText::new("No GitHub repos loaded.")
                    .monospace()
                    .size(11.0)
                    .color(palette.ink_muted),
            );
        }

        for hit in &self.results {
            let Some(repo) = hit.github_repo.as_deref() else {
                continue;
            };
            let enabled = !settings.is_github_repo_disabled(repo);
            let is_mod = hit.is_minecraft_mod.unwrap_or(false);
            let is_inst = installed_map.contains_key(&repo.to_ascii_lowercase());

            ui.horizontal(|ui| {
                let tog_lbl = if enabled { "ON " } else { "OFF" };
                let tog_tone = if enabled {
                    ButtonTone::Focus
                } else {
                    ButtonTone::Subtle
                };
                if theme::term_button(ui, palette, tog_lbl, tog_tone).clicked() {
                    actions.push(ModsAction::ToggleGitHubRepo {
                        repo: repo.to_string(),
                        enabled: !enabled,
                    });
                }
                if is_mod {
                    theme::term_badge(ui, "MOD", palette.mr, palette.mr_bg);
                } else {
                    theme::term_badge(ui, "APP", palette.ink_muted, palette.surface);
                }
                let name_txt = if is_inst {
                    format!("● {}", hit.title)
                } else {
                    hit.title.clone()
                };
                let name_col = if !enabled {
                    palette.ink_muted
                } else if is_mod {
                    palette.ink
                } else {
                    palette.ink_dim
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(name_txt)
                            .monospace()
                            .size(11.0)
                            .color(name_col),
                    )
                    .truncate(),
                );
            });
            ui.add_space(2.0);
        }

        ui.add_space(8.0);
        theme::term_divider(ui, palette);
        theme::section_header(ui, palette, "ADD GITHUB REPO", palette.meta);
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.gh_add_repo_input)
                    .hint_text("owner/repo")
                    .font(egui::FontId::monospace(11.0))
                    .desired_width((ui.available_width() - 38.0).max(90.0)),
            );
            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let add_clicked = theme::term_button(ui, palette, "+", ButtonTone::GitHub).clicked();
            if (add_clicked || enter) && !self.gh_add_repo_input.trim().is_empty() {
                let raw = self.gh_add_repo_input.trim().to_string();
                if let Some((o, r)) = parse_repo_spec(&raw) {
                    actions.push(ModsAction::AddGitHubRepo(format!("{o}/{r}")));
                    self.gh_add_repo_input.clear();
                    trigger_fetch = true;
                } else {
                    actions.push(ModsAction::Toast(
                        ToastTone::Warn,
                        format!("Enter 'owner/repo' or a GitHub URL (got '{raw}')."),
                    ));
                }
            }
        });
        trigger_fetch
    }
}
