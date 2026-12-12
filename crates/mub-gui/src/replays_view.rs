//! Flashback Replays Manager & Splicer (`07 REPLAYS`).
//! Authored by Neon to match ModsUndBots's 4-theme terminal aesthetic.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Local, Utc};
use eframe::egui::{
    self, Color32, ColorImage, CornerRadius, FontId, Id, Margin, Pos2, Rect, RichText, Sense,
    Stroke, StrokeKind, TextureHandle, TextureOptions, Vec2,
};
use mub_core::{
    LauncherSettings, OrphanedTempRecording, ProfileKind, ProfileStore, ReplayClip, ReplaySession,
    ReplaySessionStatus, ReplayWorkspaceScan, SpliceOptions, SpliceProgress, SplicedReplayRecord,
    clip_preview_path, extract_clip_icon,
};

use crate::theme::{self, ButtonTone, Palette};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplaysLeftTab {
    Sessions,
    Spliced,
    Recover,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionFilter {
    All,
    Live,
    Ready,
    Spliced,
}

pub enum ReplaysAction {
    Rescan,
    ToggleAutoSplice,
    SpliceSession {
        session: ReplaySession,
        ordered_clip_ids: Vec<String>,
        options: SpliceOptions,
        target_query: Option<String>,
    },
    CancelSplice,
    /// Drop a waiting job from the splice queue by its job id.
    RemoveQueuedSplice(u64),
    /// Move a waiting job to the front of the splice queue.
    PrioritizeQueuedSplice(u64),
    ClearSpliceQueue,
    RecoverOrphan(OrphanedTempRecording),
    DiscardOrphan(OrphanedTempRecording),
    SendSpliced {
        spliced_path: PathBuf,
        target_query: String,
    },
    OpenPath(PathBuf),
    DeleteSpliced(SplicedReplayRecord),
    ArchiveRaw(ReplaySession),
    DeleteRaw(ReplaySession),
    DetectModrinthTargets,
    AddExternalTarget {
        name: String,
        path: PathBuf,
    },
    RemoveExternalTarget(String),
}

struct LoadedIcon {
    size: [usize; 2],
    pixels: Vec<Color32>,
}

struct IconLoader {
    pending: Arc<Mutex<HashSet<PathBuf>>>,
    loaded: Arc<Mutex<HashMap<PathBuf, Option<LoadedIcon>>>>,
}

impl IconLoader {
    fn new() -> Self {
        Self {
            pending: Arc::new(Mutex::new(HashSet::new())),
            loaded: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn request(&self, path: &Path, ctx: &egui::Context) {
        let p = path.to_path_buf();
        if let Ok(loaded) = self.loaded.lock()
            && loaded.contains_key(&p)
        {
            return;
        }
        if let Ok(mut pend) = self.pending.lock() {
            if !pend.insert(p.clone()) {
                return;
            }
        } else {
            return;
        }
        let pending = Arc::clone(&self.pending);
        let loaded = Arc::clone(&self.loaded);
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("mub-replay-icon".into())
            .spawn(move || {
                let decoded = extract_clip_icon(&p).and_then(|bytes| {
                    let img = image::load_from_memory(&bytes).ok()?.to_rgba8();
                    let (w, h) = img.dimensions();
                    let pixels = img
                        .pixels()
                        .map(|px| Color32::from_rgba_unmultiplied(px[0], px[1], px[2], px[3]))
                        .collect();
                    Some(LoadedIcon {
                        size: [w as usize, h as usize],
                        pixels,
                    })
                });
                if let Ok(mut map) = loaded.lock() {
                    map.insert(p.clone(), decoded);
                }
                if let Ok(mut pend) = pending.lock() {
                    pend.remove(&p);
                }
                ctx.request_repaint();
            })
            .ok();
    }

    fn drain_into(&self, ctx: &egui::Context, cache: &mut HashMap<PathBuf, Option<TextureHandle>>) {
        let items: Vec<(PathBuf, Option<LoadedIcon>)> = if let Ok(mut map) = self.loaded.lock() {
            map.drain().collect()
        } else {
            return;
        };
        for (path, icon) in items {
            let tex = icon.map(|ic| {
                let tex_opts = if ic.size[0] <= 64 && ic.size[1] <= 64 {
                    TextureOptions::NEAREST
                } else {
                    TextureOptions::LINEAR
                };
                let img = ColorImage {
                    size: ic.size,
                    pixels: ic.pixels,
                };
                ctx.load_texture(
                    format!("replay_icon_{}", path.display()),
                    img,
                    tex_opts,
                )
            });
            cache.insert(path, tex);
        }
    }
}

/// A splice request waiting for the running splice to finish.
#[derive(Clone)]
pub struct QueuedSplice {
    pub job_id: u64,
    pub session: ReplaySession,
    pub options: SpliceOptions,
    pub target_query: Option<String>,
}

impl QueuedSplice {
    pub fn clip_count(&self) -> usize {
        let dropped: HashSet<&str> = self.options.drop_clip_ids.iter().map(|s| s.as_str()).collect();
        self.session
            .clips
            .iter()
            .filter(|c| !dropped.contains(c.clip_id.as_str()))
            .count()
    }
}

pub struct ReplaysViewState {
    pub scan: ReplayWorkspaceScan,
    pub scanning: bool,
    pub left_tab: ReplaysLeftTab,
    pub filter: SessionFilter,
    pub search: String,
    pub selected_session_id: Option<String>,
    pub selected_clip_idx: usize,

    // Per-session curation state (session_id -> ordered clip_ids, excluded clip_ids)
    clip_orders: HashMap<String, Vec<String>>,
    excluded_clips: HashMap<String, HashSet<String>>,

    // Splice dock controls
    output_name: String,
    output_name_for_session: String,
    pub insert_markers: bool,
    pub deduplicate_chunks: bool,
    pub selected_target_key: String, // "" = library only, else profile id or external target id

    // Live streaming splice progress
    pub splicing: bool,
    pub splice_progress: Option<SpliceProgress>,
    pub splice_cancel: Option<Arc<AtomicBool>>,
    /// The job being spliced right now (shown at the top of the queue panel).
    pub splice_running: Option<QueuedSplice>,
    /// Jobs waiting to run, in order. Each runs multithreaded once it starts.
    pub splice_queue: VecDeque<QueuedSplice>,
    pub next_splice_job_id: u64,

    // Modals
    pub show_targets_modal: bool,
    new_target_name: String,
    new_target_path: String,
    confirm_delete_raw: Option<ReplaySession>,
    pub send_target_for_spliced: HashMap<String, String>,

    // Lazy icon.png thumbnail cache
    icon_loader: IconLoader,
    icon_textures: HashMap<PathBuf, Option<TextureHandle>>,
}

impl Default for ReplaysViewState {
    fn default() -> Self {
        Self::new()
    }
}

impl ReplaysViewState {
    pub fn new() -> Self {
        Self {
            scan: ReplayWorkspaceScan::default(),
            scanning: false,
            left_tab: ReplaysLeftTab::Sessions,
            filter: SessionFilter::All,
            search: String::new(),
            selected_session_id: None,
            selected_clip_idx: 0,
            clip_orders: HashMap::new(),
            excluded_clips: HashMap::new(),
            output_name: String::new(),
            output_name_for_session: String::new(),
            insert_markers: true,
            deduplicate_chunks: true,
            selected_target_key: String::new(),
            splicing: false,
            splice_progress: None,
            splice_cancel: None,
            splice_running: None,
            splice_queue: VecDeque::new(),
            next_splice_job_id: 1,
            show_targets_modal: false,
            new_target_name: String::new(),
            new_target_path: String::new(),
            confirm_delete_raw: None,
            send_target_for_spliced: HashMap::new(),
            icon_loader: IconLoader::new(),
            icon_textures: HashMap::new(),
        }
    }

    pub fn apply_scan(&mut self, scan: ReplayWorkspaceScan, default_target: Option<&str>) {
        self.scanning = false;
        self.scan = scan;

        // Drop failed lookups or 64x64 zip icons when a crisp sidecar .preview.png now exists on disk.
        self.icon_textures.retain(|zip_path, cached| {
            let Some(tex) = cached else {
                return false;
            };
            if tex.size()[0] <= 64 && clip_preview_path(zip_path).is_file() {
                return false;
            }
            true
        });

        for s in &self.scan.sessions {
            let entry = self
                .clip_orders
                .entry(s.session_id.clone())
                .or_insert_with(|| s.clips.iter().map(|c| c.clip_id.clone()).collect());
            let valid: HashSet<&str> = s.clips.iter().map(|c| c.clip_id.as_str()).collect();
            entry.retain(|id| valid.contains(id.as_str()));
            for c in &s.clips {
                if !entry.iter().any(|id| id == &c.clip_id) {
                    entry.push(c.clip_id.clone());
                }
            }
        }

        if let Some(sel) = &self.selected_session_id
            && !self.scan.sessions.iter().any(|s| &s.session_id == sel)
        {
            self.selected_session_id = None;
        }
        if self.selected_session_id.is_none() {
            self.selected_session_id = self.scan.sessions.first().map(|s| s.session_id.clone());
            self.selected_clip_idx = 0;
        }
        if self.selected_target_key.is_empty()
            && let Some(def) = default_target
        {
            self.selected_target_key = def.to_string();
        }
    }

    pub fn live_recording_count(&self) -> usize {
        self.scan
            .sessions
            .iter()
            .filter(|s| s.status == ReplaySessionStatus::Live)
            .count()
    }

    pub fn orphan_count(&self) -> usize {
        self.scan.orphaned_temps.len()
    }

    pub fn ready_unspliced_count(&self) -> usize {
        self.scan
            .sessions
            .iter()
            .filter(|s| s.status == ReplaySessionStatus::Ready)
            .count()
    }

    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        palette: &Palette,
        profiles: &ProfileStore,
        settings: &LauncherSettings,
    ) -> Vec<ReplaysAction> {
        let mut actions = Vec::new();
        self.icon_loader.drain_into(ui.ctx(), &mut self.icon_textures);

        let targets = build_target_choices(profiles, settings);

        // 1. Header bar
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("FLASHBACK REPLAYS")
                    .monospace()
                    .size(16.0)
                    .strong()
                    .color(palette.ink),
            );
            let live_n = self.live_recording_count();
            if live_n > 0 {
                theme::term_badge(
                    ui,
                    &format!("● {live_n} LIVE REC"),
                    palette.danger,
                    palette.danger_bg,
                );
            }
            ui.label(
                RichText::new(format!(
                    "{} sessions · {} spliced",
                    self.scan.sessions.len(),
                    self.scan.spliced_records.len()
                ))
                .monospace()
                .size(11.5)
                .color(palette.ink_dim),
            );

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let rescan_lbl = if self.scanning { "SCANNING..." } else { "RESCAN" };
                if theme::term_button(ui, palette, rescan_lbl, ButtonTone::Secondary).clicked()
                    && !self.scanning
                {
                    actions.push(ReplaysAction::Rescan);
                }

                let orphan_n = self.scan.orphaned_temps.len();
                let rec_tone = if orphan_n > 0 {
                    ButtonTone::Warn
                } else {
                    ButtonTone::Subtle
                };
                if theme::term_button(
                    ui,
                    palette,
                    &format!("RECOVER ({orphan_n})"),
                    rec_tone,
                )
                .clicked()
                {
                    self.left_tab = ReplaysLeftTab::Recover;
                }

                if theme::term_button(
                    ui,
                    palette,
                    &format!("TARGETS ({})", targets.len()),
                    ButtonTone::Secondary,
                )
                .clicked()
                {
                    self.show_targets_modal = true;
                }

                let auto_lbl = if settings.replay_auto_splice {
                    "AUTO-SPLICE: ON"
                } else {
                    "AUTO-SPLICE: OFF"
                };
                let auto_tone = if settings.replay_auto_splice {
                    ButtonTone::Modrinth
                } else {
                    ButtonTone::Subtle
                };
                if theme::term_button(ui, palette, auto_lbl, auto_tone).clicked() {
                    actions.push(ReplaysAction::ToggleAutoSplice);
                }
            });
        });

        ui.add_space(6.0);
        theme::term_divider(ui, palette);

        // 1b. Splice queue: the running job plus everything waiting behind it
        if self.splicing || !self.splice_queue.is_empty() {
            self.ui_splice_queue(ui, palette, &mut actions);
            ui.add_space(6.0);
        }

        // 2. Main 2-column split
        let total_w = ui.available_width();
        let left_w = 296.0_f32.min((total_w * 0.34).max(230.0));
        let avail_h = ui.available_height().max(320.0);

        ui.horizontal_top(|ui| {
            let pane_inner_w = (left_w - 16.0).max(200.0);
            let pane_inner_h = (avail_h - 16.0).max(200.0);
            // LEFT PANE
            ui.allocate_ui_with_layout(
                Vec2::new(left_w, avail_h),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    theme::term_box(ui, palette.panel, palette.border, Margin::same(8), |ui| {
                        ui.set_width(pane_inner_w);
                        self.ui_left_pane(ui, palette, &targets, pane_inner_h, &mut actions);
                    });
                },
            );

            ui.add_space(8.0);

            // RIGHT MAIN STAGE
            let right_w = (ui.available_width()).max(320.0);
            ui.allocate_ui_with_layout(
                Vec2::new(right_w, avail_h),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("replays_right_scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            self.ui_right_stage(ui, palette, &targets, &mut actions);
                        });
                },
            );
        });

        // 3. Modals
        if self.show_targets_modal {
            self.ui_targets_modal(ui.ctx(), palette, profiles, settings, &mut actions);
        }
        if let Some(session_to_del) = self.confirm_delete_raw.clone() {
            self.ui_confirm_delete_raw_modal(ui.ctx(), palette, &session_to_del, &mut actions);
        }

        actions
    }

    fn ui_left_pane(
        &mut self,
        ui: &mut egui::Ui,
        palette: &Palette,
        targets: &[TargetChoice],
        pane_inner_h: f32,
        actions: &mut Vec<ReplaysAction>,
    ) {
        let top_y = ui.cursor().top();
        ui.horizontal(|ui| {
            let proj_lbl = format!("PROJECTS ({})", self.scan.sessions.len());
            if theme::term_tab(
                ui,
                palette,
                &proj_lbl,
                self.left_tab == ReplaysLeftTab::Sessions,
            )
            .clicked()
            {
                self.left_tab = ReplaysLeftTab::Sessions;
            }
            if theme::term_tab(
                ui,
                palette,
                "SPLICED",
                self.left_tab == ReplaysLeftTab::Spliced,
            )
            .clicked()
            {
                self.left_tab = ReplaysLeftTab::Spliced;
            }
            let rec_lbl = format!("RECOVER({})", self.scan.orphaned_temps.len());
            if theme::term_tab(
                ui,
                palette,
                &rec_lbl,
                self.left_tab == ReplaysLeftTab::Recover,
            )
            .clicked()
            {
                self.left_tab = ReplaysLeftTab::Recover;
            }
        });
        ui.add_space(6.0);

        match self.left_tab {
            ReplaysLeftTab::Sessions => {
                let w = ui.available_width();
                let (_, _, _) =
                    theme::term_search_bar(ui, palette, &mut self.search, "/", "job, bot...", w);
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    for (f, lbl) in [
                        (SessionFilter::All, "ALL"),
                        (SessionFilter::Live, "LIVE"),
                        (SessionFilter::Ready, "READY"),
                        (SessionFilter::Spliced, "SPLICED"),
                    ] {
                        let active = self.filter == f;
                        let tone = if active {
                            ButtonTone::Focus
                        } else {
                            ButtonTone::Subtle
                        };
                        if theme::term_button(ui, palette, lbl, tone).clicked() {
                            self.filter = f;
                        }
                    }
                });
                ui.add_space(6.0);

                let q = self.search.trim().to_ascii_lowercase();
                let sessions: Vec<ReplaySession> = self
                    .scan
                    .sessions
                    .iter()
                    .filter(|s| {
                        let status_ok = match self.filter {
                            SessionFilter::All => true,
                            SessionFilter::Live => s.status == ReplaySessionStatus::Live,
                            SessionFilter::Ready => {
                                matches!(
                                    s.status,
                                    ReplaySessionStatus::Ready | ReplaySessionStatus::Partial
                                )
                            }
                            SessionFilter::Spliced => s.status == ReplaySessionStatus::Spliced,
                        };
                        if !status_ok {
                            return false;
                        }
                        if q.is_empty() {
                            return true;
                        }
                        s.project_name.to_ascii_lowercase().contains(&q)
                            || s.job_id.to_ascii_lowercase().contains(&q)
                            || s.session_id.to_ascii_lowercase().contains(&q)
                            || s.bots.iter().any(|b| b.to_ascii_lowercase().contains(&q))
                    })
                    .cloned()
                    .collect();

                let used_h = (ui.cursor().top() - top_y).max(0.0);
                let list_h = (pane_inner_h - used_h).max(120.0);
                egui::ScrollArea::vertical()
                    .id_salt("replays_sessions_list")
                    .max_height(list_h)
                    .min_scrolled_height(list_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if sessions.is_empty() {
                            ui.add_space(16.0);
                            ui.label(
                                RichText::new("No replay sessions found.")
                                    .monospace()
                                    .size(11.5)
                                    .color(palette.ink_muted),
                            );
                            return;
                        }
                        for s in &sessions {
                            let selected =
                                self.selected_session_id.as_deref() == Some(s.session_id.as_str());
                            let bg = if selected {
                                palette.raised
                            } else {
                                palette.surface
                            };
                            let border = if selected {
                                palette.focus
                            } else {
                                palette.border
                            };
                            let resp = theme::term_box(ui, bg, border, Margin::same(8), |ui| {
                                ui.set_width(ui.available_width());
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let (lbl, fg, bbg) = status_badge_style(s.status, palette);
                                        theme::term_badge(ui, lbl, fg, bbg);
                                        ui.with_layout(
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                let title = if s.project_name.is_empty() {
                                                    s.session_id.as_str()
                                                } else {
                                                    s.project_name.as_str()
                                                };
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(title)
                                                            .monospace()
                                                            .size(12.0)
                                                            .strong()
                                                            .color(palette.ink),
                                                    )
                                                    .truncate(),
                                                );
                                            },
                                        );
                                    },
                                );
                                ui.add_space(2.0);
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(format!(
                                                "{} · {}",
                                                fmt_duration_ms(s.total_duration_ms),
                                                fmt_bytes(s.total_raw_bytes)
                                            ))
                                            .monospace()
                                            .size(10.5)
                                            .color(palette.ink_dim),
                                        );
                                        ui.with_layout(
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(format!(
                                                            "{} · {} clips",
                                                            if s.job_id.is_empty() {
                                                                "local"
                                                            } else {
                                                                &s.job_id
                                                            },
                                                            s.clips.len()
                                                        ))
                                                        .monospace()
                                                        .size(10.5)
                                                        .color(palette.ink_dim),
                                                    )
                                                    .truncate(),
                                                );
                                            },
                                        );
                                    },
                                );
                                ui.add_space(4.0);
                                ui.horizontal_wrapped(|ui| {
                                    for bot in s.bots.iter().take(4) {
                                        let bc = bot_color(bot, palette);
                                        theme::term_badge_bordered(
                                            ui,
                                            bot,
                                            bc,
                                            palette.bg,
                                            palette.border,
                                        );
                                    }
                                    if !s.gaps.is_empty() {
                                        theme::term_badge(
                                            ui,
                                            &format!("!{} gap", s.gaps.len()),
                                            palette.warn,
                                            palette.warn_bg,
                                        );
                                    }
                                });
                            })
                            .response
                            .interact(Sense::click());
                            if resp.clicked() {
                                self.selected_session_id = Some(s.session_id.clone());
                                self.selected_clip_idx = 0;
                            }
                            ui.add_space(5.0);
                        }
                    });
            }
            ReplaysLeftTab::Spliced => {
                let records = self.scan.spliced_records.clone();
                let used_h = (ui.cursor().top() - top_y).max(0.0);
                let list_h = (pane_inner_h - used_h).max(120.0);
                egui::ScrollArea::vertical()
                    .id_salt("replays_spliced_list")
                    .max_height(list_h)
                    .min_scrolled_height(list_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if records.is_empty() {
                            ui.add_space(16.0);
                            ui.label(
                                RichText::new("No spliced replays yet.")
                                    .monospace()
                                    .size(11.5)
                                    .color(palette.ink_muted),
                            );
                            return;
                        }
                        for rec in &records {
                            theme::term_box(
                                ui,
                                palette.surface,
                                palette.border,
                                Margin::same(8),
                                |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&rec.name)
                                                .monospace()
                                                .size(11.5)
                                                .strong()
                                                .color(palette.ink),
                                        )
                                        .truncate(),
                                    );
                                    ui.add_space(2.0);
                                    ui.horizontal(|ui| {
                                        let dur_ms = (rec.total_ticks as i64) * 50;
                                        ui.label(
                                            RichText::new(format!(
                                                "{} · {}",
                                                fmt_duration_ms(dur_ms),
                                                fmt_bytes(rec.output_bytes)
                                            ))
                                            .monospace()
                                            .size(10.5)
                                            .color(palette.ink_dim),
                                        );
                                        if rec.total_chunk_packets > 0
                                            && rec.unique_chunk_packets < rec.total_chunk_packets
                                        {
                                            let saved_pct = ((rec.total_chunk_packets
                                                - rec.unique_chunk_packets)
                                                * 100)
                                                / rec.total_chunk_packets;
                                            theme::term_badge(
                                                ui,
                                                &format!("-{saved_pct}%"),
                                                palette.mr,
                                                palette.mr_bg,
                                            );
                                        }
                                    });
                                    if let Some(last_dest) = rec.exported_targets.last() {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(format!(
                                                    "Sent: {}",
                                                    last_dest
                                                        .parent()
                                                        .and_then(|p| p.parent())
                                                        .and_then(|p| p.parent())
                                                        .and_then(|p| p.file_name())
                                                        .map(|n| n.to_string_lossy().to_string())
                                                        .unwrap_or_else(|| {
                                                            last_dest.display().to_string()
                                                        })
                                                ))
                                                .monospace()
                                                .size(10.0)
                                                .color(palette.ink_muted),
                                            )
                                            .truncate(),
                                        );
                                    }
                                    ui.add_space(4.0);
                                    ui.horizontal(|ui| {
                                        let default_t = targets
                                            .first()
                                            .map(|t| t.query.clone())
                                            .unwrap_or_default();
                                        let chosen = self
                                            .send_target_for_spliced
                                            .entry(rec.id.clone())
                                            .or_insert(default_t);
                                        if !targets.is_empty()
                                            && theme::term_button(
                                                ui,
                                                palette,
                                                "SEND",
                                                ButtonTone::Focus,
                                            )
                                            .clicked()
                                        {
                                            actions.push(ReplaysAction::SendSpliced {
                                                spliced_path: rec.output_path.clone(),
                                                target_query: chosen.clone(),
                                            });
                                        }
                                        if theme::term_button(
                                            ui,
                                            palette,
                                            "OPEN",
                                            ButtonTone::Secondary,
                                        )
                                        .clicked()
                                            && let Some(parent) = rec.output_path.parent()
                                        {
                                            actions.push(ReplaysAction::OpenPath(
                                                parent.to_path_buf(),
                                            ));
                                        }
                                        if theme::term_button(
                                            ui,
                                            palette,
                                            "DEL",
                                            ButtonTone::Danger,
                                        )
                                        .clicked()
                                        {
                                            actions.push(ReplaysAction::DeleteSpliced(rec.clone()));
                                        }
                                    });
                                },
                            );
                            ui.add_space(5.0);
                        }
                    });
            }
            ReplaysLeftTab::Recover => {
                let orphans = self.scan.orphaned_temps.clone();
                let used_h = (ui.cursor().top() - top_y).max(0.0);
                let list_h = (pane_inner_h - used_h).max(120.0);
                egui::ScrollArea::vertical()
                    .id_salt("replays_recover_list")
                    .max_height(list_h)
                    .min_scrolled_height(list_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if orphans.is_empty() {
                            ui.add_space(16.0);
                            ui.label(
                                RichText::new("✓ No orphaned temp recordings found.")
                                    .monospace()
                                    .size(11.5)
                                    .color(palette.mr),
                            );
                            return;
                        }
                        for o in &orphans {
                            theme::term_box(
                                ui,
                                palette.surface,
                                palette.warn,
                                Margin::same(8),
                                |ui| {
                                    ui.set_width(ui.available_width());
                                    let inst = o
                                        .profile_name
                                        .as_deref()
                                        .unwrap_or(o.profile_id.as_str());
                                    ui.label(
                                        RichText::new(format!("CRASHED TEMP · {inst}"))
                                            .monospace()
                                            .size(11.5)
                                            .strong()
                                            .color(palette.warn),
                                    );
                                    if let Some(ip) = &o.in_progress {
                                        ui.label(
                                            RichText::new(format!(
                                                "{} ({} · seg #{:02})",
                                                ip.project_name, ip.job_id, ip.segment_seq
                                            ))
                                            .monospace()
                                            .size(10.5)
                                            .color(palette.ink),
                                        );
                                    }
                                    ui.label(
                                        RichText::new(format!(
                                            "Dead PID {} · {}/{} chunks · {}",
                                            o.flashback_pid
                                                .map(|p| p.to_string())
                                                .unwrap_or_else(|| "?".into()),
                                            o.existing_chunk_count,
                                            o.chunk_count,
                                            fmt_bytes(o.size_bytes)
                                        ))
                                        .monospace()
                                        .size(10.0)
                                        .color(palette.ink_muted),
                                    );
                                    ui.add_space(4.0);
                                    ui.horizontal(|ui| {
                                        if theme::term_button(
                                            ui,
                                            palette,
                                            "RECOVER TO CLIP",
                                            ButtonTone::Warn,
                                        )
                                        .clicked()
                                        {
                                            actions.push(ReplaysAction::RecoverOrphan(o.clone()));
                                        }
                                        if theme::term_button(
                                            ui,
                                            palette,
                                            "DISCARD",
                                            ButtonTone::Danger,
                                        )
                                        .clicked()
                                        {
                                            actions.push(ReplaysAction::DiscardOrphan(o.clone()));
                                        }
                                    });
                                },
                            );
                            ui.add_space(6.0);
                        }
                    });
            }
        }
    }

    fn ui_right_stage(
        &mut self,
        ui: &mut egui::Ui,
        palette: &Palette,
        targets: &[TargetChoice],
        actions: &mut Vec<ReplaysAction>,
    ) {
        let Some(session) = self
            .selected_session_id
            .as_deref()
            .and_then(|id| self.scan.sessions.iter().find(|s| s.session_id == id))
            .cloned()
        else {
            theme::term_surface(ui, palette, |ui| {
                ui.set_width(ui.available_width());
                ui.add_space(16.0);
                theme::section_header(ui, palette, "NO REPLAY SESSION SELECTED", palette.focus);
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "Enable 'Record Flashback Replay' when submitting a Fleet job in Manhattan (or run '/fleet record <jobId> on').\n\
                         Bots running via ModsUndBots automatically save 10-minute clips and sidecars into replays/raw/ for splicing here.",
                    )
                    .monospace()
                    .size(11.5)
                    .color(palette.ink_dim),
                );
                ui.add_space(10.0);
            });
            return;
        };

        let ordered_ids = self
            .clip_orders
            .entry(session.session_id.clone())
            .or_insert_with(|| session.clips.iter().map(|c| c.clip_id.clone()).collect())
            .clone();
        let clip_map: HashMap<&str, &ReplayClip> = session
            .clips
            .iter()
            .map(|c| (c.clip_id.as_str(), c))
            .collect();
        let ordered_clips: Vec<ReplayClip> = ordered_ids
            .iter()
            .filter_map(|id| clip_map.get(id.as_str()).copied().cloned())
            .collect();

        if !ordered_clips.is_empty() && self.selected_clip_idx >= ordered_clips.len() {
            self.selected_clip_idx = 0;
        }
        let excluded_set = self
            .excluded_clips
            .entry(session.session_id.clone())
            .or_default()
            .clone();

        let included_clips: Vec<&ReplayClip> = ordered_clips
            .iter()
            .filter(|c| c.zip_exists && !excluded_set.contains(&c.clip_id))
            .collect();
        let inc_dur_ms: i64 = included_clips
            .iter()
            .map(|c| clip_duration_ms(c))
            .sum();
        let inc_raw_bytes: u64 = included_clips.iter().map(|c| c.file_size_bytes).sum();

        // A. Session Header Card
        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(format!(
                        "{} · {} raw",
                        fmt_duration_ms(inc_dur_ms),
                        fmt_bytes(inc_raw_bytes)
                    ))
                    .monospace()
                    .size(11.5)
                    .color(palette.ink_dim),
                );
                for bot in &session.bots {
                    let bc = bot_color(bot, palette);
                    theme::term_badge_bordered(ui, bot, bc, palette.bg, palette.border);
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let title = if session.project_name.is_empty() {
                        session.session_id.as_str()
                    } else {
                        session.project_name.as_str()
                    };
                    let (st_lbl, st_fg, st_bg) = status_badge_style(session.status, palette);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        theme::term_badge(ui, st_lbl, st_fg, st_bg);
                        if !session.job_id.is_empty() {
                            theme::term_badge_bordered(
                                ui,
                                &session.job_id,
                                palette.ink_dim,
                                palette.bg,
                                palette.border,
                            );
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(title)
                                        .monospace()
                                        .size(14.5)
                                        .strong()
                                        .color(palette.ink),
                                )
                                .truncate(),
                            );
                        });
                    });
                });
            });
            ui.add_space(2.0);
            let gap_summary = if session.gaps.is_empty() {
                "0 gaps".to_string()
            } else {
                let total_gap_s: i64 =
                    session.gaps.iter().map(|g| g.duration_ms / 1000).sum();
                format!("{} gap(s) ({total_gap_s}s total)", session.gaps.len())
            };
            ui.label(
                RichText::new(format!(
                    "{} · MC {} · {} · session {}",
                    if session.dimension.is_empty() {
                        "minecraft:overworld"
                    } else {
                        &session.dimension
                    },
                    if session.mc_version.is_empty() {
                        "?"
                    } else {
                        &session.mc_version
                    },
                    gap_summary,
                    session.session_id
                ))
                .monospace()
                .size(10.5)
                .color(palette.ink_muted),
            );
        });

        ui.add_space(8.0);

        // B. Top Preview Deck: Screenshot (icon.png) + 2D Spatial Coverage Map
        let active_clip = ordered_clips.get(self.selected_clip_idx).cloned();
        let deck_w = ui.available_width();
        let half_w = ((deck_w - 8.0) * 0.5).max(200.0);

        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                Vec2::new(half_w, 250.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    theme::term_surface(ui, palette, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            theme::section_header(
                                ui,
                                palette,
                                "CLIP SCREENSHOT PREVIEW",
                                palette.ink_muted,
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if !ordered_clips.is_empty() {
                                        if theme::term_button(
                                            ui,
                                            palette,
                                            "NEXT ▶",
                                            ButtonTone::Subtle,
                                        )
                                        .clicked()
                                        {
                                            self.selected_clip_idx =
                                                (self.selected_clip_idx + 1) % ordered_clips.len();
                                        }
                                        ui.label(
                                            RichText::new(format!(
                                                "{}/{}",
                                                self.selected_clip_idx + 1,
                                                ordered_clips.len()
                                            ))
                                            .monospace()
                                            .size(11.0)
                                            .color(palette.ink_dim),
                                        );
                                        if theme::term_button(
                                            ui,
                                            palette,
                                            "◀ PREV",
                                            ButtonTone::Subtle,
                                        )
                                        .clicked()
                                        {
                                            self.selected_clip_idx = (self.selected_clip_idx
                                                + ordered_clips.len()
                                                - 1)
                                                % ordered_clips.len();
                                        }
                                    }
                                },
                            );
                        });
                        ui.add_space(4.0);

                        if let Some(clip) = &active_clip {
                            if clip.zip_exists && !self.icon_textures.contains_key(&clip.zip_path) {
                                self.icon_loader.request(&clip.zip_path, ui.ctx());
                            }
                            let preview_w = ui.available_width();
                            let preview_h = 162.0;
                            let (rect, _) = ui.allocate_exact_size(
                                Vec2::new(preview_w, preview_h),
                                Sense::hover(),
                            );
                            let p = ui.painter();
                            p.rect_filled(rect, CornerRadius::ZERO, palette.bg);
                            match self.icon_textures.get(&clip.zip_path) {
                                Some(Some(tex)) => {
                                    let img_sz = tex.size_vec2();
                                    let scale = (rect.width() / img_sz.x.max(1.0))
                                        .min(rect.height() / img_sz.y.max(1.0));
                                    let draw_sz = img_sz * scale;
                                    let draw_rect =
                                        Rect::from_center_size(rect.center(), draw_sz);
                                    p.image(
                                        tex.id(),
                                        draw_rect,
                                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                        Color32::WHITE,
                                    );
                                }
                                None if clip.zip_exists => {
                                    p.text(
                                        rect.center(),
                                        egui::Align2::CENTER_CENTER,
                                        "Loading clip preview...",
                                        FontId::monospace(11.0),
                                        palette.ink_dim,
                                    );
                                }
                                _ => {
                                    let msg = if !clip.zip_exists {
                                        "Clip archive missing on disk"
                                    } else {
                                        "No preview available for this clip"
                                    };
                                    p.text(
                                        rect.center(),
                                        egui::Align2::CENTER_CENTER,
                                        msg,
                                        FontId::monospace(11.0),
                                        palette.ink_muted,
                                    );
                                }
                            }
                            p.rect_stroke(
                                rect,
                                CornerRadius::ZERO,
                                Stroke::new(1.0_f32, palette.border_hi),
                                StrokeKind::Inside,
                            );

                            ui.add_space(4.0);
                            let xyz = clip
                                .sidecar
                                .path_samples
                                .last()
                                .map(|pt| format!("XYZ {}, {}, {}", pt.x, pt.y, pt.z))
                                .unwrap_or_else(|| "XYZ —".into());
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "#{:02} {} · {} · {} ticks",
                                        clip.sidecar.segment_seq,
                                        clip.sidecar.bot_name,
                                        xyz,
                                        clip.sidecar.duration_ticks
                                    ))
                                    .monospace()
                                    .size(10.5)
                                    .color(palette.ink_dim),
                                );
                            });
                        } else {
                            ui.label(
                                RichText::new("No finished clips yet (recording in progress).")
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.ink_muted),
                            );
                        }
                    });
                },
            );

            ui.add_space(8.0);

            ui.allocate_ui_with_layout(
                Vec2::new(half_w, 250.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    theme::term_surface(ui, palette, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            theme::section_header(
                                ui,
                                palette,
                                "2D SPATIAL BOT TRAILS",
                                palette.ink_muted,
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    for bot in session.bots.iter().take(4) {
                                        ui.label(
                                            RichText::new(format!("● {bot}"))
                                                .monospace()
                                                .size(10.0)
                                                .color(bot_color(bot, palette)),
                                        );
                                    }
                                },
                            );
                        });
                        ui.add_space(4.0);
                        paint_spatial_map(
                            ui,
                            palette,
                            &ordered_clips,
                            &excluded_set,
                            self.selected_clip_idx,
                            ui.available_width(),
                            184.0,
                        );
                    });
                },
            );
        });

        ui.add_space(8.0);

        // C. Multi-Bot Timeline Strip
        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                theme::section_header(
                    ui,
                    palette,
                    "MULTI-BOT TIMELINE (CLICK: INSPECT · RIGHT-CLICK: TOGGLE)",
                    palette.ink_muted,
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    for (col, lbl) in [
                        (palette.mr, "Done"),
                        (palette.danger, "Kick/Gap"),
                        (palette.bot, "Handoff"),
                        (palette.player, "10m Rot"),
                    ] {
                        ui.label(RichText::new(format!("■ {lbl}")).monospace().size(10.0).color(col));
                    }
                });
            });
            ui.add_space(6.0);
            if let Some((clicked, toggled)) = paint_timeline_strip(
                ui,
                palette,
                &session,
                &ordered_clips,
                &excluded_set,
                self.selected_clip_idx,
            ) {
                if let Some(idx) = clicked {
                    self.selected_clip_idx = idx;
                }
                if let Some(clip_id) = toggled {
                    let set = self
                        .excluded_clips
                        .entry(session.session_id.clone())
                        .or_default();
                    if !set.remove(&clip_id) {
                        set.insert(clip_id);
                    }
                }
            }
        });

        ui.add_space(8.0);

        // D. Curated Clip Table
        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                theme::section_header(
                    ui,
                    palette,
                    &format!(
                        "CLIPS ({}/{} SELECTED FOR SPLICE)",
                        included_clips.len(),
                        ordered_clips.len()
                    ),
                    palette.ink_muted,
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::term_button(ui, palette, "INVERT", ButtonTone::Subtle).clicked() {
                        let set = self
                            .excluded_clips
                            .entry(session.session_id.clone())
                            .or_default();
                        for c in &ordered_clips {
                            if !set.remove(&c.clip_id) {
                                set.insert(c.clip_id.clone());
                            }
                        }
                    }
                    if theme::term_button(ui, palette, "SELECT ALL", ButtonTone::Subtle).clicked() {
                        self.excluded_clips.remove(&session.session_id);
                    }
                });
            });
            ui.add_space(6.0);

            let mut swap_req: Option<(usize, usize)> = None;
            for (idx, clip) in ordered_clips.iter().enumerate() {
                let is_selected = idx == self.selected_clip_idx;
                let mut included = clip.zip_exists && !excluded_set.contains(&clip.clip_id);
                let row_bg = if is_selected {
                    palette.raised
                } else {
                    palette.bg
                };
                let row_border = if is_selected {
                    palette.focus
                } else {
                    palette.border
                };

                let resp = theme::term_box(
                    ui,
                    row_bg,
                    row_border,
                    Margin::symmetric(8, 5),
                    |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            if theme::term_toggle(ui, palette, &mut included, "", palette.focus)
                                .changed()
                            {
                                let set = self
                                    .excluded_clips
                                    .entry(session.session_id.clone())
                                    .or_default();
                                if included {
                                    set.remove(&clip.clip_id);
                                } else {
                                    set.insert(clip.clip_id.clone());
                                }
                            }
                            if ui
                                .add_enabled(
                                    idx > 0,
                                    egui::Button::new(
                                        RichText::new("▲").monospace().size(10.0),
                                    ),
                                )
                                .clicked()
                            {
                                swap_req = Some((idx, idx - 1));
                            }
                            if ui
                                .add_enabled(
                                    idx + 1 < ordered_clips.len(),
                                    egui::Button::new(
                                        RichText::new("▼").monospace().size(10.0),
                                    ),
                                )
                                .clicked()
                            {
                                swap_req = Some((idx, idx + 1));
                            }

                            ui.label(
                                RichText::new(format!("#{:02}", clip.sidecar.segment_seq))
                                    .monospace()
                                    .size(11.5)
                                    .strong()
                                    .color(palette.ink),
                            );
                            let bc = bot_color(&clip.sidecar.bot_name, palette);
                            theme::term_badge_bordered(
                                ui,
                                &clip.sidecar.bot_name,
                                bc,
                                palette.surface,
                                palette.border,
                            );

                            ui.label(
                                RichText::new(fmt_time_window(
                                    clip.sidecar.start_utc_ms,
                                    clip.sidecar.end_utc_ms,
                                ))
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_dim),
                            );
                            ui.label(
                                RichText::new(fmt_duration_ms(clip_duration_ms(clip)))
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.ink),
                            );

                            let reason = if !clip.sidecar.end_reason.is_empty() {
                                clip.sidecar.end_reason.to_ascii_uppercase()
                            } else if !clip.sidecar.start_reason.is_empty() {
                                clip.sidecar.start_reason.to_ascii_uppercase()
                            } else {
                                "SEGMENT".into()
                            };
                            let r_col = reason_color(&reason, palette);
                            theme::term_badge_bordered(
                                ui,
                                &reason,
                                r_col,
                                palette.surface,
                                r_col,
                            );

                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let (st_txt, st_col) = if !clip.zip_exists {
                                        ("MISSING", palette.danger)
                                    } else if clip.is_recovered {
                                        ("RECOVERED", palette.warn)
                                    } else {
                                        ("OK", palette.mr)
                                    };
                                    ui.label(
                                        RichText::new(st_txt)
                                            .monospace()
                                            .size(10.5)
                                            .strong()
                                            .color(st_col),
                                    );
                                    ui.label(
                                        RichText::new(fmt_bytes(clip.file_size_bytes))
                                            .monospace()
                                            .size(11.0)
                                            .color(palette.ink_dim),
                                    );
                                },
                            );
                        });
                    },
                )
                .response
                .interact(Sense::click());
                if resp.clicked() {
                    self.selected_clip_idx = idx;
                }
                ui.add_space(3.0);
            }

            if let Some((a, b)) = swap_req
                && let Some(ord) = self.clip_orders.get_mut(&session.session_id)
                && a < ord.len()
                && b < ord.len()
            {
                ord.swap(a, b);
                self.selected_clip_idx = b;
            }
        });

        ui.add_space(8.0);

        // E. Bottom Splice & Cleanup Dock
        if self.output_name_for_session != session.session_id {
            let base = if session.project_name.is_empty() {
                session.session_id.clone()
            } else {
                session.project_name.replace(' ', "_")
            };
            self.output_name = format!("{}_{}", base, Local::now().format("%Y-%m-%d"));
            self.output_name_for_session = session.session_id.clone();
        }

        theme::term_raised(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("OUTPUT:")
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.output_name)
                        .desired_width(220.0)
                        .font(FontId::monospace(11.5)),
                );

                ui.label(
                    RichText::new("SEND TO:")
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
                let current_lbl = if self.selected_target_key.is_empty() {
                    "MUB Library Only".to_string()
                } else {
                    targets
                        .iter()
                        .find(|t| t.query == self.selected_target_key)
                        .map(|t| t.label.clone())
                        .unwrap_or_else(|| self.selected_target_key.clone())
                };
                egui::ComboBox::from_id_salt("replay_target_combo")
                    .selected_text(current_lbl)
                    .width(230.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.selected_target_key,
                            String::new(),
                            "MUB Library Only (replays/spliced/)",
                        );
                        for t in targets {
                            ui.selectable_value(
                                &mut self.selected_target_key,
                                t.query.clone(),
                                &t.label,
                            );
                        }
                    });

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let already_listed = self
                        .splice_running
                        .iter()
                        .chain(self.splice_queue.iter())
                        .any(|j| j.session.session_id == session.session_id);
                    let can_splice = !included_clips.is_empty() && !already_listed;
                    let btn_lbl = if already_listed {
                        "IN SPLICE QUEUE".to_string()
                    } else if self.splicing {
                        format!("+ QUEUE {} CLIPS", included_clips.len())
                    } else {
                        format!("▶ SPLICE {} CLIPS", included_clips.len())
                    };
                    if ui
                        .add_enabled_ui(can_splice, |ui| {
                            theme::term_button(ui, palette, &btn_lbl, ButtonTone::Cta)
                        })
                        .inner
                        .clicked()
                    {
                        let dropped: Vec<String> = ordered_clips
                            .iter()
                            .filter(|c| !c.zip_exists || excluded_set.contains(&c.clip_id))
                            .map(|c| c.clip_id.clone())
                            .collect();
                        let opts = SpliceOptions {
                            output_name: if self.output_name.trim().is_empty() {
                                session.session_id.clone()
                            } else {
                                self.output_name.trim().to_string()
                            },
                            deduplicate_chunks: self.deduplicate_chunks,
                            insert_handoff_markers: self.insert_markers,
                            drop_clip_ids: dropped,
                            threads: 0,
                        };
                        let target_query = if self.selected_target_key.is_empty() {
                            None
                        } else {
                            Some(self.selected_target_key.clone())
                        };
                        actions.push(ReplaysAction::SpliceSession {
                            session: session.clone(),
                            ordered_clip_ids: ordered_ids.clone(),
                            options: opts,
                            target_query,
                        });
                    }
                });
            });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                theme::term_toggle(
                    ui,
                    palette,
                    &mut self.insert_markers,
                    "Auto-insert handoff markers",
                    palette.focus,
                );
                theme::term_toggle(
                    ui,
                    palette,
                    &mut self.deduplicate_chunks,
                    "Deduplicate chunk caches (SHA-1)",
                    palette.mr,
                );
                if self.deduplicate_chunks && inc_raw_bytes > 0 {
                    let est = (inc_raw_bytes as f64 * 0.45) as u64;
                    theme::term_badge(
                        ui,
                        &format!("{} -> ~{} est.", fmt_bytes(inc_raw_bytes), fmt_bytes(est)),
                        palette.mr,
                        palette.mr_bg,
                    );
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let is_live = session.status == ReplaySessionStatus::Live;
                    if ui
                        .add_enabled_ui(!is_live && !self.splicing, |ui| {
                            theme::term_button(ui, palette, "DELETE RAW", ButtonTone::Danger)
                        })
                        .inner
                        .clicked()
                    {
                        self.confirm_delete_raw = Some(session.clone());
                    }
                    if ui
                        .add_enabled_ui(!is_live && !self.splicing, |ui| {
                            theme::term_button(ui, palette, "ARCHIVE RAW", ButtonTone::Secondary)
                        })
                        .inner
                        .clicked()
                    {
                        actions.push(ReplaysAction::ArchiveRaw(session.clone()));
                    }
                });
            });

        });
    }

    fn ui_splice_queue(
        &mut self,
        ui: &mut egui::Ui,
        palette: &Palette,
        actions: &mut Vec<ReplaysAction>,
    ) {
        theme::term_raised(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("SPLICE QUEUE")
                        .monospace()
                        .size(11.5)
                        .strong()
                        .color(palette.ink),
                );
                let waiting = self.splice_queue.len();
                theme::term_badge(
                    ui,
                    &format!(
                        "{} running · {waiting} waiting",
                        usize::from(self.splicing)
                    ),
                    palette.focus,
                    palette.focus_bg,
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if waiting > 0
                        && theme::term_button(ui, palette, "CLEAR QUEUE", ButtonTone::Subtle)
                            .clicked()
                    {
                        actions.push(ReplaysAction::ClearSpliceQueue);
                    }
                });
            });

            if self.splicing {
                ui.add_space(4.0);
                let name = self
                    .splice_running
                    .as_ref()
                    .map(|j| j.options.output_name.clone())
                    .unwrap_or_default();
                let (frac, msg) = if let Some(prog) = &self.splice_progress {
                    let f = if prog.fraction > 0.0 {
                        prog.fraction.clamp(0.02, 0.99)
                    } else if prog.total_clips > 0 {
                        (prog.current_clip as f32 / prog.total_clips as f32).clamp(0.05, 0.99)
                    } else {
                        0.05
                    };
                    (f, format!("[{}] {}", prog.phase, prog.message))
                } else {
                    (0.02, "Preparing multithreaded splice...".to_string())
                };
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("▶ {name}  {:>3.0}%", frac * 100.0))
                            .monospace()
                            .size(11.0)
                            .strong()
                            .color(palette.focus),
                    );
                    ui.label(
                        RichText::new(msg)
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_dim),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::term_button(ui, palette, "CANCEL", ButtonTone::Danger).clicked() {
                            if let Some(flag) = &self.splice_cancel {
                                flag.store(true, Ordering::Relaxed);
                            }
                            actions.push(ReplaysAction::CancelSplice);
                        }
                    });
                });
                theme::term_progress_bar(ui, palette, frac, ui.available_width());
            }

            for (pos, job) in self.splice_queue.iter().enumerate() {
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "{:>2}. {}  ·  {} clips",
                            pos + 1,
                            job.options.output_name,
                            job.clip_count()
                        ))
                        .monospace()
                        .size(11.0)
                        .color(palette.ink),
                    );
                    if let Some(t) = &job.target_query {
                        ui.label(
                            RichText::new(format!("-> {t}"))
                                .monospace()
                                .size(10.5)
                                .color(palette.ink_muted),
                        );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::term_button(ui, palette, "✕", ButtonTone::Subtle)
                            .on_hover_text("Remove from queue")
                            .clicked()
                        {
                            actions.push(ReplaysAction::RemoveQueuedSplice(job.job_id));
                        }
                        if pos > 0
                            && theme::term_button(ui, palette, "▲ NEXT", ButtonTone::Subtle)
                                .on_hover_text("Run this one next")
                                .clicked()
                        {
                            actions.push(ReplaysAction::PrioritizeQueuedSplice(job.job_id));
                        }
                    });
                });
            }
        });
    }

    fn ui_targets_modal(
        &mut self,
        ctx: &egui::Context,
        palette: &Palette,
        profiles: &ProfileStore,
        settings: &LauncherSettings,
        actions: &mut Vec<ReplaysAction>,
    ) {
        let mut open = self.show_targets_modal;
        egui::Window::new("FLASHBACK OUTPUT TARGETS")
            .id(Id::new("mub_replay_targets_modal"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(540.0)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(
                        "Spliced replays are stored in replays/spliced/ and hardlinked (instant, 0 extra space on the same drive) or copied into the chosen profile.",
                    )
                    .monospace()
                    .size(11.0)
                    .color(palette.ink_dim),
                );
                ui.add_space(8.0);
                theme::section_header(ui, palette, "MUB PLAYER PROFILES (AUTO)", palette.player);
                ui.add_space(4.0);
                let players: Vec<_> = profiles
                    .profiles
                    .iter()
                    .filter(|p| p.kind == ProfileKind::Player)
                    .collect();
                if players.is_empty() {
                    ui.label(
                        RichText::new("No Player profiles yet.")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                } else {
                    for p in players {
                        ui.horizontal(|ui| {
                            theme::term_badge(ui, "PLAYER", palette.player, palette.player_bg);
                            ui.label(
                                RichText::new(&p.name)
                                    .monospace()
                                    .size(11.5)
                                    .color(palette.ink),
                            );
                        });
                    }
                }

                ui.add_space(8.0);
                theme::section_header(
                    ui,
                    palette,
                    "EXTERNAL FLASHBACK FOLDERS (MODRINTH / CUSTOM)",
                    palette.mr,
                );
                ui.add_space(4.0);
                if settings.replay_external_targets.is_empty() {
                    ui.label(
                        RichText::new("None configured. Click DETECT MODRINTH PROFILES below.")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                } else {
                    for t in &settings.replay_external_targets {
                        theme::term_box(
                            ui,
                            palette.surface,
                            palette.border,
                            Margin::symmetric(8, 5),
                            |ui| {
                                ui.horizontal(|ui| {
                                    theme::term_badge(
                                        ui,
                                        &t.source.to_ascii_uppercase(),
                                        palette.mr,
                                        palette.mr_bg,
                                    );
                                    ui.vertical(|ui| {
                                        ui.label(
                                            RichText::new(&t.name)
                                                .monospace()
                                                .size(11.5)
                                                .strong()
                                                .color(palette.ink),
                                        );
                                        ui.label(
                                            RichText::new(t.path.display().to_string())
                                                .monospace()
                                                .size(10.0)
                                                .color(palette.ink_muted),
                                        );
                                    });
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if theme::term_button(
                                                ui,
                                                palette,
                                                "REMOVE",
                                                ButtonTone::Danger,
                                            )
                                            .clicked()
                                            {
                                                actions.push(
                                                    ReplaysAction::RemoveExternalTarget(
                                                        t.id.clone(),
                                                    ),
                                                );
                                            }
                                        },
                                    );
                                });
                            },
                        );
                        ui.add_space(3.0);
                    }
                }

                ui.add_space(8.0);
                theme::term_divider(ui, palette);
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.new_target_name)
                            .hint_text("Label (e.g. RenderProfile)")
                            .desired_width(140.0)
                            .font(FontId::monospace(11.0)),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.new_target_path)
                            .hint_text("Path to .../flashback/replays")
                            .desired_width(240.0)
                            .font(FontId::monospace(11.0)),
                    );
                    if theme::term_button(ui, palette, "+ ADD", ButtonTone::Focus).clicked()
                        && !self.new_target_path.trim().is_empty()
                    {
                        let name = if self.new_target_name.trim().is_empty() {
                            "Custom Target".to_string()
                        } else {
                            self.new_target_name.trim().to_string()
                        };
                        actions.push(ReplaysAction::AddExternalTarget {
                            name,
                            path: PathBuf::from(self.new_target_path.trim()),
                        });
                        self.new_target_name.clear();
                        self.new_target_path.clear();
                    }
                });

                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if theme::term_button(
                        ui,
                        palette,
                        "DETECT MODRINTH PROFILES",
                        ButtonTone::Modrinth,
                    )
                    .clicked()
                    {
                        actions.push(ReplaysAction::DetectModrinthTargets);
                    }
                });
            });
        self.show_targets_modal = open;
    }

    fn ui_confirm_delete_raw_modal(
        &mut self,
        ctx: &egui::Context,
        palette: &Palette,
        session: &ReplaySession,
        actions: &mut Vec<ReplaysAction>,
    ) {
        let mut keep_open = true;
        egui::Window::new("DELETE RAW CLIPS?")
            .id(Id::new("mub_replay_delete_raw_modal"))
            .collapsible(false)
            .resizable(false)
            .default_width(420.0)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(format!(
                        "Permanently delete {} raw clip(s) ({}) for '{}'?",
                        session.clips.len(),
                        fmt_bytes(session.total_raw_bytes),
                        if session.project_name.is_empty() {
                            &session.session_id
                        } else {
                            &session.project_name
                        }
                    ))
                    .monospace()
                    .size(11.5)
                    .color(palette.ink),
                );
                if session.spliced_records.is_empty() {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("! Warning: this session has NOT been spliced yet.")
                            .monospace()
                            .size(11.0)
                            .color(palette.warn),
                    );
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if theme::term_button(ui, palette, "CONFIRM DELETE", ButtonTone::Danger)
                        .clicked()
                    {
                        actions.push(ReplaysAction::DeleteRaw(session.clone()));
                        keep_open = false;
                    }
                    if theme::term_button(ui, palette, "CANCEL", ButtonTone::Secondary).clicked() {
                        keep_open = false;
                    }
                });
            });
        if !keep_open {
            self.confirm_delete_raw = None;
        }
    }
}

struct TargetChoice {
    query: String,
    label: String,
}

fn build_target_choices(profiles: &ProfileStore, settings: &LauncherSettings) -> Vec<TargetChoice> {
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

fn bot_color(bot: &str, p: &Palette) -> Color32 {
    let cols = [p.player, p.bot, p.mr, p.cf, p.focus, p.meta];
    let hash: usize = bot
        .bytes()
        .fold(0usize, |acc, b| acc.wrapping_mul(31).wrapping_add(b as usize));
    cols[hash % cols.len()]
}

fn status_badge_style(status: ReplaySessionStatus, p: &Palette) -> (&'static str, Color32, Color32) {
    match status {
        ReplaySessionStatus::Live => ("● LIVE", p.danger, p.danger_bg),
        ReplaySessionStatus::Ready => ("READY", p.focus, p.focus_bg),
        ReplaySessionStatus::Partial => ("PARTIAL", p.warn, p.warn_bg),
        ReplaySessionStatus::Spliced => ("✓ SPLICED", p.mr, p.mr_bg),
    }
}

fn reason_color(reason: &str, p: &Palette) -> Color32 {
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

fn clip_duration_ms(clip: &ReplayClip) -> i64 {
    let span = clip.sidecar.end_utc_ms - clip.sidecar.start_utc_ms;
    if span > 0 {
        span
    } else {
        (clip.sidecar.duration_ticks as i64) * 50
    }
}

fn fmt_duration_ms(ms: i64) -> String {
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

fn fmt_time_window(start_ms: i64, end_ms: i64) -> String {
    let fmt = |ms: i64| -> String {
        DateTime::<Utc>::from_timestamp_millis(ms)
            .map(|dt| dt.with_timezone(&Local).format("%H:%M").to_string())
            .unwrap_or_else(|| "--:--".into())
    };
    format!("{}–{}", fmt(start_ms), fmt(end_ms))
}

fn fmt_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn paint_spatial_map(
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
            let stroke_w = if idx == selected_idx { 3.0_f32 } else { 1.8_f32 };
            p.add(egui::Shape::line(pts.clone(), Stroke::new(stroke_w, draw_col)));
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

fn paint_timeline_strip(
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
    let fixed_w = (gap_count as f32) * (gap_w + spacing)
        + (clips.len().saturating_sub(1) as f32) * spacing;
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

                let rect =
                    Rect::from_min_size(Pos2::new(cursor_x, outer_rect.top()), Vec2::new(w, height));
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
                let stroke_w = if idx == selected_idx { 2.0_f32 } else { 1.0_f32 };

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
                p.circle_filled(
                    Pos2::new(rect.right() - 7.0, rect.top() + 10.0),
                    3.0,
                    r_col,
                );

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
