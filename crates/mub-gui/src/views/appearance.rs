use eframe::egui;
use mub_core::fs_util::atomic_write_bytes;

use crate::app::{MubApp, ToastTone};
use crate::widgets::theme::{self, Palette, ThemePreset};

impl MubApp {
    pub fn ui_appearance(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, palette: &Palette) {
        ui.horizontal_wrapped(|ui| {
            for preset in ThemePreset::ALL {
                if theme::theme_swatch_card(ui, palette, preset, self.theme_preset == preset)
                    .clicked()
                {
                    self.settings.ui_colors.clear();
                    self.set_theme_preset(ctx, preset);
                }
            }
        });

        let mut changed = false;
        ui.horizontal_wrapped(|ui| {
            ui.label("Font");
            for (id, label) in [
                ("", "System terminal"),
                ("monospace", "Bundled monospace"),
                ("proportional", "Bundled proportional"),
                ("custom", "Custom"),
            ] {
                if id == "custom" && !self.paths.root.join("ui-font.ttf").is_file() {
                    continue;
                }
                changed |= ui
                    .selectable_value(&mut self.settings.ui_font, id.into(), label)
                    .changed();
            }
            if theme::term_button(ui, palette, "CHOOSE FONT…", theme::ButtonTone::Secondary)
                .clicked()
                && let Some(path) = rfd::FileDialog::new()
                    .add_filter("Font", &["ttf", "otf"])
                    .pick_file()
            {
                let result = std::fs::read(path)
                    .map_err(|e| e.to_string())
                    .and_then(|bytes| {
                        ttf_parser::Face::parse(&bytes, 0).map_err(|e| e.to_string())?;
                        atomic_write_bytes(&self.paths.root.join("ui-font.ttf"), &bytes)
                            .map_err(|e| e.to_string())
                    });
                match result {
                    Ok(()) => {
                        self.settings.ui_font = "custom".into();
                        theme::invalidate_font_choice(ctx);
                        changed = true;
                    }
                    Err(error) => {
                        self.push_toast(ToastTone::Danger, format!("Could not load font: {error}"))
                    }
                }
            }
        });
        let scale = egui::Slider::new(&mut self.settings.ui_scale, 0.75..=1.5)
            .step_by(0.05)
            .custom_formatter(|n, _| format!("{:.0}%", n * 100.0))
            .text("UI scale");
        changed |= ui.add(scale).changed();

        egui::CollapsingHeader::new("Palette colors").show(ui, |ui| {
            if theme::term_button(
                ui,
                palette,
                "RESET COLORS TO PRESET",
                theme::ButtonTone::Secondary,
            )
            .clicked()
            {
                self.settings.ui_colors.clear();
                changed = true;
            }
            let mut effective =
                Palette::for_preset(self.theme_preset).customized(&self.settings.ui_colors);
            egui::Grid::new("custom_palette_colors")
                .num_columns(4)
                .spacing([12.0, 5.0])
                .show(ui, |ui| {
                    for (idx, &(key, label, access)) in Palette::COLOR_ROLES.iter().enumerate() {
                        let color = access(&mut effective);
                        ui.label(label);
                        if ui.color_edit_button_srgba(color).changed() {
                            self.settings
                                .ui_colors
                                .insert(key.into(), color.to_srgba_unmultiplied());
                            changed = true;
                        }
                        if idx % 2 == 1 {
                            ui.end_row();
                        }
                    }
                });
        });

        egui::CollapsingHeader::new("Icon license").show(ui, |ui| {
            ui.label(include_str!("../../assets/LUCIDE-LICENSE.txt"));
        });

        if changed {
            theme::apply_appearance(ctx, self.theme_preset, &self.settings);
            match self.settings.save(&self.paths.settings_file()) {
                Ok(()) => self.refresh_settings_mtime(),
                Err(error) => self.push_toast(
                    ToastTone::Danger,
                    format!("Could not save appearance: {error}"),
                ),
            }
        }
    }
}
