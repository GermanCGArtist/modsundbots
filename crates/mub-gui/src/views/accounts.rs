use eframe::egui::{self, Color32, RichText};
use mub_core::{Account, AccountRole, MsaAuthClient, fleet_server_key, import_fleet_bots};

use crate::app::{BgEvent, MubApp, ToastTone};
use crate::widgets::theme::{self, ButtonTone, Palette};

impl MubApp {
    fn import_fleet_bots_clicked(&mut self) {
        let server = self.fleet_import_server.trim().to_string();
        if let Err(e) = fleet_server_key(&server) {
            self.push_toast(
                ToastTone::Danger,
                format!("Enter the server's address: {e}"),
            );
            return;
        }
        let Some(file) = rfd::FileDialog::new()
            .set_title("Fleet bot pairing file")
            .add_filter("Pairing file", &["json"])
            .pick_file()
        else {
            return;
        };
        match import_fleet_bots(&self.paths.accounts_file(), &file, &server) {
            Ok(result) => {
                self.update_accounts(|_| {}); // shows what the import wrote
                self.fleet_import_server.clear();
                self.push_toast(ToastTone::Bot, result.to_string());
            }
            Err(e) => self.push_toast(ToastTone::Danger, format!("Import failed: {e:#}")),
        }
    }

    pub fn ui_accounts(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.set_max_width((ui.available_width() - 260.0).max(180.0));
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("ACCOUNTS")
                            .monospace()
                            .size(16.0)
                            .strong()
                            .color(palette.ink),
                    );
                    ui.label(
                        RichText::new(format!("[{:02}]", self.accounts.accounts.len()))
                            .monospace()
                            .size(14.0)
                            .strong()
                            .color(palette.player),
                    );
                });
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Microsoft (MSA) player/bot tokens & local offline bot identities.",
                        )
                        .monospace()
                        .size(11.5)
                        .color(palette.ink_muted),
                    )
                    .truncate(),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::term_button(ui, palette, "[+] MSA BOT", ButtonTone::Bot).clicked() {
                    self.start_msa_login(AccountRole::Bot);
                }
                if theme::term_button(ui, palette, "[+] MSA PLAYER", ButtonTone::Player).clicked() {
                    self.start_msa_login(AccountRole::Player);
                }
            });
        });
        theme::term_divider(ui, palette);
        ui.add_space(4.0);

        if let Some(role) = self.pending_live_auth {
            let auth_url = MsaAuthClient::live_authorize_url();
            theme::term_raised(ui, palette, |ui| {
                ui.set_width(ui.available_width());
                theme::section_header(
                    ui,
                    palette,
                    &format!("MICROSOFT SIGN-IN ({role})"),
                    palette.player,
                );
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("1. Open Microsoft login:")
                            .monospace()
                            .size(11.5)
                            .color(palette.ink_dim),
                    );
                    ui.hyperlink_to(
                        RichText::new("login.live.com")
                            .monospace()
                            .size(11.5)
                            .color(palette.player),
                        &auth_url,
                    );
                    if theme::term_button(ui, palette, "COPY URL", ButtonTone::Secondary).clicked()
                    {
                        ui.ctx().copy_text(auth_url.clone());
                        self.push_toast(ToastTone::Focus, "Copied Microsoft login URL");
                    }
                });
                ui.label(
                    RichText::new(
                        "2. After signing in, paste the final redirect URL (https://login.live.com/oauth20_desktop.srf?code=...):",
                    )
                    .monospace()
                    .size(11.0)
                    .color(palette.ink_muted),
                );
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.live_auth_code_input)
                            .hint_text("https://login.live.com/oauth20_desktop.srf?code=...")
                            .font(egui::FontId::monospace(11.5))
                            .desired_width(400.0),
                    );
                    if theme::term_button(ui, palette, "COMPLETE SIGN-IN", ButtonTone::Cta)
                        .clicked()
                    {
                        self.complete_live_login(role);
                    }
                    if theme::term_button(ui, palette, "CANCEL", ButtonTone::Subtle).clicked() {
                        self.pending_live_auth = None;
                        self.live_auth_code_input.clear();
                    }
                });
            });
            ui.add_space(8.0);
        }

        if let Some((dev, role)) = &self.pending_device_code {
            theme::term_raised(ui, palette, |ui| {
                ui.set_width(ui.available_width());
                theme::section_header(
                    ui,
                    palette,
                    &format!("MICROSOFT DEVICE CODE ({role})"),
                    palette.warn,
                );
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("1. Open:").monospace().color(palette.ink_dim));
                    ui.hyperlink(&dev.verification_uri);
                });
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("2. Enter code:")
                            .monospace()
                            .color(palette.ink_dim),
                    );
                    theme::term_badge(ui, &dev.user_code, palette.mr, palette.mr_bg);
                    if theme::term_button(ui, palette, "COPY CODE", ButtonTone::Secondary).clicked()
                    {
                        ui.ctx().copy_text(dev.user_code.clone());
                    }
                });
            });
            ui.add_space(8.0);
        }

        // Offline quick-add bar
        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("QUICK OFFLINE:")
                        .monospace()
                        .size(11.5)
                        .color(palette.ink_muted),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.new_offline_name)
                        .hint_text("username (e.g. Bot04)")
                        .font(egui::FontId::monospace(12.0))
                        .desired_width(180.0),
                );
                let role_lbl = format!(
                    "ROLE: {}",
                    if self.new_offline_role == AccountRole::Bot {
                        "BOT"
                    } else {
                        "PLAYER"
                    }
                );
                let role_tone = if self.new_offline_role == AccountRole::Bot {
                    ButtonTone::Bot
                } else {
                    ButtonTone::Player
                };
                if theme::term_button(ui, palette, &role_lbl, role_tone).clicked() {
                    self.new_offline_role = match self.new_offline_role {
                        AccountRole::Bot => AccountRole::Player,
                        AccountRole::Player => AccountRole::Bot,
                    };
                }
                if theme::term_button(ui, palette, "[+] ADD", ButtonTone::Cta).clicked()
                    && !self.new_offline_name.trim().is_empty()
                {
                    let name = self.new_offline_name.trim().to_string();
                    let role = self.new_offline_role;
                    let acc = Account::new_offline(&name, role);
                    self.update_accounts(|s| s.upsert(acc.clone()));
                    self.new_offline_name.clear();
                    self.push_toast(
                        if role == AccountRole::Bot {
                            ToastTone::Bot
                        } else {
                            ToastTone::Player
                        },
                        format!("Added offline {role} '{name}'"),
                    );
                }
            });
        });
        ui.add_space(4.0);
        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("FLEET BOTS:")
                        .monospace()
                        .size(11.5)
                        .color(palette.ink_muted),
                )
                .on_hover_text(
                    "Bots your own server admits without Minecraft accounts. Run /fleet bots add on the server, then copy config/manhattan-fleet-bots-pairing.json to this PC.",
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.fleet_import_server)
                        .hint_text("server address")
                        .font(egui::FontId::monospace(12.0))
                        .desired_width(180.0),
                );
                if theme::term_button(ui, palette, "IMPORT PAIRING FILE…", ButtonTone::Cta)
                    .clicked()
                {
                    self.import_fleet_bots_clicked();
                }
            });
        });
        ui.add_space(8.0);

        let mut to_remove: Option<String> = None;
        let mut to_refresh: Vec<Account> = Vec::new();

        egui::ScrollArea::vertical().show(ui, |ui| {
            for acc in &self.accounts.accounts {
                let (role_fg, role_bg, role_lbl) = match acc.role {
                    AccountRole::Player => (palette.player, palette.player_bg, "PLAYER"),
                    AccountRole::Bot => (palette.bot, palette.bot_bg, "BOT"),
                };
                let confirming = self.confirm_delete_account.as_deref() == Some(&acc.id);

                theme::term_row(ui, palette, |ui| {
                    ui.set_width(ui.available_width());
                    let acct_right_w = 210.0_f32;
                    let acct_mid_w = (ui.available_width() - 36.0 - acct_right_w - 20.0).max(160.0);

                    ui.horizontal(|ui| {
                        theme::paint_avatar_tile(ui, &acc.username, role_fg, role_bg, 36.0);
                        ui.add_space(6.0);
                        ui.allocate_ui_with_layout(
                            egui::vec2(acct_mid_w, 0.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                ui.set_width(acct_mid_w);
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new(&acc.username)
                                            .monospace()
                                            .size(13.5)
                                            .strong()
                                            .color(palette.ink),
                                    );
                                    theme::term_badge(ui, role_lbl, role_fg, role_bg);
                                    if acc.is_msa() {
                                        theme::term_badge_bordered(
                                            ui,
                                            "MSA",
                                            palette.meta,
                                            palette.meta_bg,
                                            palette.border_hi,
                                        );
                                        if acc.is_token_valid() {
                                            theme::term_badge(
                                                ui,
                                                "● TOKEN OK",
                                                palette.mr,
                                                palette.mr_bg,
                                            );
                                        } else {
                                            theme::term_badge(
                                                ui,
                                                "! NEEDS REFRESH",
                                                palette.warn,
                                                palette.warn_bg,
                                            );
                                        }
                                    } else if let Some(server) = &acc.fleet_server {
                                        theme::term_badge_bordered(
                                            ui,
                                            &format!("FLEET {server}"),
                                            palette.meta,
                                            palette.meta_bg,
                                            palette.border_hi,
                                        );
                                    } else {
                                        theme::term_badge_bordered(
                                            ui,
                                            "OFFLINE",
                                            palette.ink_muted,
                                            Color32::TRANSPARENT,
                                            palette.border,
                                        );
                                    }
                                });
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!("UUID: {}", acc.mc_uuid))
                                            .monospace()
                                            .size(11.0)
                                            .color(palette.ink_muted),
                                    )
                                    .truncate(),
                                );
                            },
                        );

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if confirming {
                                if theme::term_button(
                                    ui,
                                    palette,
                                    "CONFIRM DEL",
                                    ButtonTone::Danger,
                                )
                                .clicked()
                                {
                                    to_remove = Some(acc.id.clone());
                                }
                                if theme::term_button(ui, palette, "CANCEL", ButtonTone::Secondary)
                                    .clicked()
                                {
                                    self.confirm_delete_account = None;
                                }
                            } else {
                                if theme::term_button(ui, palette, "DEL", ButtonTone::Danger)
                                    .clicked()
                                {
                                    self.confirm_delete_account = Some(acc.id.clone());
                                }
                                if acc.is_msa()
                                    && theme::term_button(
                                        ui,
                                        palette,
                                        "REFRESH",
                                        ButtonTone::Secondary,
                                    )
                                    .clicked()
                                {
                                    to_refresh.push(acc.clone());
                                }
                            }
                        });
                    });
                });
                ui.add_space(5.0);
            }
        });

        for acc in to_refresh {
            let client_id = self.settings.msa_client_id.clone();
            let tx = self.tx.clone();
            self.rt.spawn(async move {
                let client = MsaAuthClient::new(client_id);
                match client.refresh_account(&acc).await {
                    Ok(refreshed) => {
                        let _ = tx.send(BgEvent::AccountRefreshed(refreshed));
                    }
                    Err(e) => {
                        let _ = tx.send(BgEvent::Toast(
                            ToastTone::Danger,
                            format!("Token refresh failed: {e}"),
                        ));
                    }
                }
            });
        }

        if let Some(id) = to_remove {
            self.confirm_delete_account = None;
            let removed_name = self
                .accounts
                .get(&id)
                .map(|a| a.username.clone())
                .unwrap_or_else(|| id.clone());
            self.update_accounts(|s| {
                s.remove(&id);
            });

            let mut unassigned = 0usize;
            for p in &mut self.profiles.profiles {
                if p.account_id.as_deref() == Some(&id) {
                    p.account_id = None;
                    unassigned += 1;
                }
            }
            if unassigned > 0 {
                self.save_profiles();
            }
            self.push_toast(
                ToastTone::Danger,
                format!(
                    "Removed account '{removed_name}'{}",
                    if unassigned > 0 {
                        format!(" (unassigned from {unassigned} profile(s))")
                    } else {
                        String::new()
                    }
                ),
            );
        }
    }
}
