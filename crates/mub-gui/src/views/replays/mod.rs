pub mod detail;
pub mod icons;
pub mod list;
pub mod paint;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use eframe::egui::{self, Margin, RichText, TextureHandle, Vec2};
use mub_core::{
    OrphanedTempRecording, ReplaySession, ReplaySessionStatus, ReplayWorkspaceScan, SpliceOptions,
    SpliceProgress, SplicedReplayRecord, clip_preview_path,
};

use self::icons::IconLoader;
use self::paint::build_target_choices;
use crate::app::AppCtx;
use crate::widgets::theme::{self, ButtonTone};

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
        let dropped: HashSet<&str> = self
            .options
            .drop_clip_ids
            .iter()
            .map(|s| s.as_str())
            .collect();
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
            cached.is_some()
                && !(cached.as_ref().is_some_and(|tex| tex.size()[0] <= 64)
                    && clip_preview_path(zip_path).is_file())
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

    pub fn ui(&mut self, ui: &mut egui::Ui, ctx: &AppCtx<'_>) -> Vec<ReplaysAction> {
        let palette = ctx.palette;
        let profiles = ctx.profiles;
        let settings = ctx.settings;
        let mut actions = Vec::new();
        self.icon_loader
            .drain_into(ui.ctx(), &mut self.icon_textures);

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
                let rescan_lbl = if self.scanning {
                    "SCANNING..."
                } else {
                    "RESCAN"
                };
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
                if theme::term_button(ui, palette, &format!("RECOVER ({orphan_n})"), rec_tone)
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
}
