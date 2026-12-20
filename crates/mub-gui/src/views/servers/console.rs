use eframe::egui::{self, CornerRadius, Margin, RichText, Stroke};
use mub_core::ServerProvider;
use tokio::runtime::Runtime;
use tokio::sync::{mpsc, watch};

use crate::widgets::theme::{self, ButtonTone, Palette};

use super::{ServerBgEvent, ServersView};

impl ServersView {
    pub fn connect_console(&mut self, rt: &Runtime, provider_id: String, server_id: String) {
        self.disconnect_console();
        let client = match self.resolve_client(&provider_id) {
            Ok(c) => c,
            Err(e) => {
                self.push_console_line(&format!("[mub error] {e}"));
                return;
            }
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        self.console_rx = Some(rx);
        self.console_cancel = Some(cancel_tx);
        self.push_console_line("[mub] Connecting to WebSocket console...");
        rt.spawn(async move {
            client.stream_console(&server_id, tx, cancel_rx).await;
        });
    }

    pub fn ui_console(
        &mut self,
        ui: &mut egui::Ui,
        rt: &Runtime,
        palette: &Palette,
        provider_id: &str,
        server_id: &str,
    ) {
        ui.horizontal(|ui| {
            if self.console_connected {
                if theme::term_button(ui, palette, "DISCONNECT", ButtonTone::Secondary).clicked() {
                    self.disconnect_console();
                }
            } else if theme::term_button(ui, palette, "CONNECT LIVE", ButtonTone::Cta).clicked() {
                self.connect_console(rt, provider_id.to_string(), server_id.to_string());
            }
            if theme::term_button(ui, palette, "CLEAR", ButtonTone::Subtle).clicked() {
                self.console_lines.clear();
            }
            ui.checkbox(&mut self.console_autoscroll, "Auto-scroll");
            ui.label(
                RichText::new("Filter:")
                    .monospace()
                    .size(11.0)
                    .color(palette.meta),
            );
            ui.add(egui::TextEdit::singleline(&mut self.console_filter).desired_width(140.0));
        });

        ui.add_space(4.0);
        let avail_h = (ui.available_height() - 40.0).max(160.0);
        egui::Frame::new()
            .fill(palette.surface)
            .stroke(Stroke::new(1.0_f32, palette.border))
            .corner_radius(CornerRadius::same(2))
            .inner_margin(Margin::same(6))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(avail_h)
                    .stick_to_bottom(self.console_autoscroll)
                    .show(ui, |ui| {
                        let filter = self.console_filter.trim().to_ascii_lowercase();
                        for line in &self.console_lines {
                            if !filter.is_empty() && !line.to_ascii_lowercase().contains(&filter) {
                                continue;
                            }
                            ui.label(
                                RichText::new(line)
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.ink),
                            );
                        }
                    });
            });

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.console_input)
                    .hint_text("Send server command (e.g. list, say hello)...")
                    .desired_width(ui.available_width() - 80.0),
            );
            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if ui.input(|i| i.key_pressed(egui::Key::ArrowUp)) && !self.console_history.is_empty() {
                let next = match self.console_history_idx {
                    None => self.console_history.len() - 1,
                    Some(i) => i.saturating_sub(1),
                };
                self.console_history_idx = Some(next);
                self.console_input = self.console_history[next].clone();
            }
            if (enter || theme::term_button(ui, palette, "SEND", ButtonTone::Cta).clicked())
                && !self.console_input.trim().is_empty()
            {
                let cmd = self.console_input.trim().to_string();
                self.console_history.push(cmd.clone());
                self.console_history_idx = None;
                self.console_input.clear();
                self.push_console_line(&format!("> {cmd}"));
                if let Ok(client) = self.resolve_client(provider_id) {
                    let sid = server_id.to_string();
                    let tx = self.bg_tx.clone();
                    rt.spawn(async move {
                        if let Err(e) = client.send_command(&sid, &cmd).await {
                            let _ = tx.send(ServerBgEvent::ActionError {
                                message: e.to_string(),
                            });
                        }
                    });
                }
            }
        });
    }
}
