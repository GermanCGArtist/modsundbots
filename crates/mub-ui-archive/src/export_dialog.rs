//! The export dialog of the Map page: video, image sequence and offline web view of one area.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText};
use mub_archive::export::{
    Area, Days, Estimate, ExportJob, Framing, ImageFormat, Progress, SIZES, Style, Summary,
    VideoOptions, changed_area, codec, estimate, export, out_of_order,
};
use mub_archive::{
    MapRenderer, MapView, StoreDay, find_ffmpeg, install_ffmpeg_tool, open_map_renderer,
};
use mub_core::{AppPaths, open_in_file_manager};
use mub_ui::format::format_bytes as fmt_bytes;
use mub_ui::theme::{self, ButtonTone, Palette};
use mub_ui::{AppCtx, ToastTone};

use super::{ArchiveAction, ArchiveBgEvent, ArchiveViewState, FolderPickTarget};

/// What is needed to open a renderer of the shown map.
#[derive(Clone)]
pub(super) struct MapSource {
    pub store_dir: PathBuf,
    pub jar: PathBuf,
    pub packs: Vec<PathBuf>,
}

impl MapSource {
    fn open(&self) -> Result<Arc<MapRenderer>, String> {
        open_map_renderer(&self.store_dir, &self.jar, &self.packs).map_err(|e| e.to_string())
    }
}

/// The settings of the dialog that decide how big the export gets.
#[derive(Clone, PartialEq)]
struct Settings {
    area: Area,
    video: bool,
    images: bool,
    web: bool,
    size: usize,
    wide: bool,
    colours: bool,
    png: bool,
    fps: u32,
    from: u32,
    to: u32,
    step: u32,
    all_days: bool,
    old_too: bool,
    out: String,
}

pub(super) struct ExportDialog {
    source: MapSource,
    /// The map settings the pictures use: dimension and heights.
    view: MapView,
    days: Vec<StoreDay>,
    settings: Settings,
    /// Looking for the part of the map that kept changing.
    finding_area: bool,
    /// The last estimate with the settings it was made for.
    estimate: Option<(Settings, Result<Estimate, String>)>,
    estimating: Option<(Settings, Arc<AtomicBool>)>,
    changed_at: Instant,
    seen: Settings,
    /// Encoder and whether an ffmpeg with it was found.
    ffmpeg: Option<(&'static str, Option<PathBuf>)>,
}

impl Drop for ExportDialog {
    fn drop(&mut self) {
        if let Some((_, cancel)) = &self.estimating {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

impl ExportDialog {
    fn job(&self, ffmpeg: Option<PathBuf>) -> ExportJob {
        let s = &self.settings;
        ExportJob {
            area: s.area,
            size: SIZES[s.size],
            framing: if s.wide {
                Framing::Wide
            } else {
                Framing::Shape
            },
            style: if s.colours {
                Style::MapColours
            } else {
                Style::Textured
            },
            dim: self.view.dim.clone(),
            lo: self.view.lo,
            hi: self.view.hi,
            days: Days {
                from: s.from,
                to: s.to,
                step: s.step,
                skip_unchanged: !s.all_days,
                out_of_order: s.old_too,
            },
            out: PathBuf::from(s.out.trim().trim_matches('"')),
            video: s.video.then(|| VideoOptions {
                ffmpeg: ffmpeg.unwrap_or_else(|| "ffmpeg".into()),
                fps: s.fps,
            }),
            images: s.images.then_some(if s.png {
                ImageFormat::Png
            } else {
                ImageFormat::Jpeg
            }),
            web: s.web,
        }
    }
}

/// A folder name without characters a file system refuses.
fn folder_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_alphanumeric() || "-_ ".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn label(text: &str, palette: &Palette) -> RichText {
    RichText::new(text)
        .monospace()
        .size(11.0)
        .color(palette.ink_muted)
}

impl ArchiveViewState {
    /// Open the dialog with a 4k video and the web view of all days. Without a selection the
    /// area is the part of the map that kept changing.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_export_dialog(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        paths: &AppPaths,
        name: &str,
        source: MapSource,
        view: MapView,
        days: Vec<StoreDay>,
        selection: Option<Area>,
    ) {
        let in_order = || days.iter().filter(|d| !out_of_order(d));
        let from = in_order().next().map_or(0, |d| d.day);
        let to = in_order().next_back().map_or(u32::MAX, |d| d.day);
        let settings = Settings {
            area: selection.unwrap_or(Area::new(0, 0, 511, 511)),
            video: true,
            images: false,
            web: true,
            size: 0,
            wide: false,
            colours: false,
            png: false,
            fps: 12,
            from,
            to,
            step: 1,
            all_days: false,
            old_too: false,
            out: paths
                .root
                .join("map_exports")
                .join(folder_name(name))
                .display()
                .to_string(),
        };
        self.export = Some(ExportDialog {
            source,
            view,
            days,
            seen: settings.clone(),
            settings,
            finding_area: false,
            estimate: None,
            estimating: None,
            changed_at: Instant::now(),
            ffmpeg: None,
        });
        if selection.is_none() {
            self.find_changed_area(rt, ctx);
        }
    }

    fn find_changed_area(&mut self, rt: &Arc<tokio::runtime::Runtime>, ctx: &egui::Context) {
        let Some(dialog) = self.export.as_mut() else {
            return;
        };
        dialog.finding_area = true;
        let (source, view) = (dialog.source.clone(), dialog.view.clone());
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        rt.spawn_blocking(move || {
            let found = source
                .open()
                .and_then(|r| changed_area(&r, &view).map_err(|e| e.to_string()));
            let _ = tx.send(ArchiveBgEvent::ExportArea(found));
            ctx.request_repaint();
        });
    }

    pub(super) fn on_export_area(
        &mut self,
        found: Result<Option<Area>, String>,
        actions: &mut Vec<ArchiveAction>,
    ) {
        let Some(dialog) = self.export.as_mut() else {
            return;
        };
        dialog.finding_area = false;
        match found {
            Ok(Some(area)) => dialog.settings.area = area,
            Ok(None) => actions.push(ArchiveAction::Toast(
                ToastTone::Warn,
                "Nothing changed over the days of this map; enter an area".into(),
            )),
            Err(e) => actions.push(ArchiveAction::Toast(ToastTone::Danger, e)),
        }
    }

    pub(super) fn on_export_estimate(&mut self, result: Option<Result<Estimate, String>>) {
        let Some(dialog) = self.export.as_mut() else {
            return;
        };
        // A cancelled estimate belongs to settings that are gone.
        if let (Some((settings, _)), Some(result)) = (dialog.estimating.take(), result) {
            dialog.estimate = Some((settings, result));
        }
    }

    pub(super) fn on_export_progress(&mut self, p: Progress) {
        self.job_done_items = p.done;
        self.job_total_items = p.total;
        self.job_progress = p.done as f32 / p.total.max(1) as f32;
        self.job_label = format!("Export [{}/{}] {}", p.done, p.total, p.what);
    }

    pub(super) fn on_export_finished(
        &mut self,
        result: Result<Summary, String>,
        actions: &mut Vec<ArchiveAction>,
    ) {
        self.job_running = false;
        self.cancel_flag = None;
        match result {
            Ok(s) if s.cancelled => {
                self.job_label = "Export cancelled".into();
                self.push_log("Map export cancelled. Images written so far are used next time.");
            }
            Ok(s) => {
                self.job_progress = 1.0;
                let msg = format!(
                    "Map export done: {} picture(s) of {}x{}, {} day(s) in the web view",
                    s.frames, s.width, s.height, s.web_days
                );
                self.job_label = msg.clone();
                self.push_log(&msg);
                for path in &s.outputs {
                    self.push_log(path.display().to_string());
                }
                self.last_export = s.outputs;
                actions.push(ArchiveAction::Toast(ToastTone::Mr, msg));
            }
            Err(e) => {
                self.job_label = "Export failed".into();
                self.push_log(format!("Map export FAILED: {e}"));
                actions.push(ArchiveAction::Toast(ToastTone::Danger, e));
            }
        }
    }

    /// Buttons that open what the last export wrote.
    pub(super) fn ui_last_export(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        if self.last_export.is_empty() {
            return;
        }
        ui.horizontal_wrapped(|ui| {
            ui.label(label("LAST EXPORT:", palette));
            for path in &self.last_export {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                let web = name == "index.html";
                let text = if web {
                    "OPEN WEB VIEW"
                } else if path.is_dir() {
                    "OPEN IMAGES"
                } else {
                    "PLAY VIDEO"
                };
                if theme::term_button(ui, palette, text, ButtonTone::Secondary)
                    .on_hover_text(path.display().to_string())
                    .clicked()
                {
                    let _ = open_in_file_manager(path);
                }
            }
            if theme::term_button(ui, palette, "OPEN FOLDER", ButtonTone::Subtle).clicked()
                && let Some(folder) = self.last_export.first().and_then(|p| p.parent())
            {
                let _ = open_in_file_manager(folder);
            }
        });
    }

    pub(super) fn set_export_folder(&mut self, path: &Path) {
        if let Some(dialog) = self.export.as_mut() {
            dialog.settings.out = path.display().to_string();
        }
    }

    /// Estimate once the settings have been left alone for a moment.
    fn keep_estimate_current(
        dialog: &mut ExportDialog,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        tx: &tokio::sync::mpsc::UnboundedSender<ArchiveBgEvent>,
    ) {
        if dialog.seen != dialog.settings {
            dialog.seen = dialog.settings.clone();
            dialog.changed_at = Instant::now();
        }
        let current = |s: &Settings| *s == dialog.settings;
        if let Some((s, cancel)) = &dialog.estimating {
            if !current(s) {
                cancel.store(true, Ordering::Relaxed);
            }
            return;
        }
        if dialog.finding_area || dialog.estimate.as_ref().is_some_and(|(s, _)| current(s)) {
            return;
        }
        let wait = Duration::from_millis(700);
        if dialog.changed_at.elapsed() < wait {
            ctx.request_repaint_after(wait);
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        dialog.estimating = Some((dialog.settings.clone(), Arc::clone(&cancel)));
        let (source, job) = (dialog.source.clone(), dialog.job(None));
        let (tx, ctx) = (tx.clone(), ctx.clone());
        rt.spawn_blocking(move || {
            let result = source
                .open()
                .and_then(|r| estimate(&r, &job, &cancel).map_err(|e| e.to_string()))
                .transpose();
            let _ = tx.send(ArchiveBgEvent::ExportEstimate(result));
            ctx.request_repaint();
        });
    }

    pub(super) fn ui_export_dialog(
        &mut self,
        ctx: &egui::Context,
        app: &AppCtx<'_>,
        actions: &mut Vec<ArchiveAction>,
    ) {
        let (rt, paths, palette) = (app.rt, app.paths, app.palette);
        let Some(mut dialog) = self.export.take() else {
            return;
        };
        let size = SIZES[dialog.settings.size];
        let encoder = codec(size).0;
        let installing = self.installing_tool == Some("ffmpeg");
        if installing {
            dialog.ffmpeg = None;
        } else if dialog.ffmpeg.as_ref().is_none_or(|f| f.0 != encoder) {
            dialog.ffmpeg = Some((encoder, find_ffmpeg(&paths.tools_dir(), encoder)));
        }
        let ffmpeg = dialog.ffmpeg.as_ref().and_then(|f| f.1.clone());

        let mut open = true;
        let (mut start, mut find, mut browse, mut install) = (false, false, false, false);
        egui::Window::new("EXPORT MAP")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_width(520.0);
                let s = &mut dialog.settings;
                egui::Grid::new("map_export_grid")
                    .num_columns(2)
                    .spacing([12.0, 8.0])
                    .show(ui, |ui| {
                        ui.label(label("AREA (X Z to X Z)", palette));
                        ui.horizontal(|ui| {
                            let a = &mut s.area;
                            ui.add(egui::DragValue::new(&mut a.x0));
                            ui.add(egui::DragValue::new(&mut a.z0));
                            ui.label("to");
                            ui.add(egui::DragValue::new(&mut a.x1));
                            ui.add(egui::DragValue::new(&mut a.z1));
                            *a = Area::new(a.x0, a.z0, a.x1, a.z1);
                            if dialog.finding_area {
                                ui.spinner();
                            } else {
                                find = ui
                                    .button("Busiest area")
                                    .on_hover_text("The part of the map that kept changing")
                                    .clicked();
                            }
                        });
                        ui.end_row();

                        ui.label(label("EXPORT", palette));
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut s.video, "Video");
                            ui.checkbox(&mut s.images, "Image sequence");
                            ui.checkbox(&mut s.web, "Web view (offline folder)");
                        });
                        ui.end_row();

                        ui.label(label("SIZE (LONG SIDE)", palette));
                        ui.horizontal(|ui| {
                            for (i, name) in ["4k", "8k", "16k"].iter().enumerate() {
                                ui.radio_value(&mut s.size, i, *name);
                            }
                            ui.separator();
                            ui.radio_value(&mut s.wide, false, "Area shape");
                            ui.radio_value(&mut s.wide, true, "16:9");
                        });
                        ui.end_row();

                        ui.label(label("STYLE", palette));
                        ui.horizontal(|ui| {
                            ui.radio_value(&mut s.colours, false, "Textured");
                            ui.radio_value(&mut s.colours, true, "Map colours");
                        });
                        ui.end_row();

                        if s.images {
                            ui.label(label("IMAGE FORMAT", palette));
                            ui.horizontal(|ui| {
                                ui.radio_value(&mut s.png, false, "JPEG 95");
                                ui.radio_value(&mut s.png, true, "PNG (lossless)");
                            });
                            ui.end_row();
                        }
                        if s.video {
                            ui.label(label("VIDEO", palette));
                            ui.horizontal(|ui| {
                                ui.add(egui::DragValue::new(&mut s.fps).range(1..=60));
                                ui.label(match encoder {
                                    "libx264" => "frames a second, H.264 .mp4",
                                    "libx265" => "frames a second, H.265 .mp4",
                                    _ => "frames a second, ProRes .mov",
                                });
                            });
                            ui.end_row();
                        }

                        ui.label(label("DAYS", palette));
                        ui.horizontal(|ui| {
                            ui.add(egui::DragValue::new(&mut s.from).prefix("from "));
                            ui.add(egui::DragValue::new(&mut s.to).prefix("to "));
                            ui.add(
                                egui::DragValue::new(&mut s.step)
                                    .range(1..=100)
                                    .prefix("every "),
                            );
                            ui.checkbox(&mut s.all_days, "keep days without change");
                        });
                        ui.end_row();

                        let old = dialog.days.iter().filter(|d| out_of_order(d)).count();
                        if old > 0 {
                            ui.label("");
                            ui.checkbox(
                                &mut s.old_too,
                                format!("include {old} old snapshot(s) filed at a later day"),
                            );
                            ui.end_row();
                        }

                        ui.label(label("FOLDER", palette));
                        ui.horizontal(|ui| {
                            ui.add(egui::TextEdit::singleline(&mut s.out).desired_width(300.0));
                            browse = ui.button("Browse").clicked();
                        });
                        ui.end_row();
                    });

                ui.add_space(6.0);
                theme::term_divider(ui, palette);
                ui.add_space(4.0);

                let s = &dialog.settings;
                let mut blocked = None;
                if !(s.video || s.images || s.web) {
                    blocked = Some("Choose video, images or web view.".to_string());
                } else if s.out.trim().is_empty() {
                    blocked = Some("Choose a folder.".to_string());
                } else if dialog.finding_area {
                    // The area fields do not hold the real area yet.
                    blocked = Some("Looking for the busiest area...".to_string());
                }
                // The estimate only informs: the export can start before it is there.
                match dialog.estimate.as_ref().filter(|(for_, _)| for_ == s) {
                    None => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(label("Measuring the size (you can start without it)...", palette));
                        });
                    }
                    Some((_, Err(e))) => {
                        ui.label(RichText::new(e).color(palette.warn));
                    }
                    Some((_, Ok(e))) => {
                        ui.label(format!(
                            "{} day(s), {} x {} pixels",
                            e.days, e.width, e.height
                        ));
                        if let Some(b) = e.image_bytes {
                            ui.label(format!("Images: about {}", fmt_bytes(b)));
                        }
                        if let Some(b) = e.video_bytes {
                            ui.label(format!("ProRes video: about {}", fmt_bytes(b)));
                        }
                        if let Some(b) = e.web_bytes {
                            ui.label(format!("Web view: roughly {}", fmt_bytes(b)));
                        }
                        if let Some(free) = e.free {
                            ui.label(format!("Free there: {}", fmt_bytes(free)));
                            // The web view is a rough guess, so it only warns.
                            if e.image_bytes.unwrap_or(0) + e.video_bytes.unwrap_or(0) > free {
                                blocked = Some("Not enough free space.".to_string());
                            } else if e.total() > free {
                                ui.label(
                                    RichText::new("The web view may not fit; pick fewer days or a smaller area.")
                                        .color(palette.warn),
                                );
                            }
                        }
                    }
                }

                if s.video && ffmpeg.is_none() {
                    blocked = Some(format!("A video needs ffmpeg with {encoder}."));
                    if installing {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Downloading ffmpeg...");
                        });
                    } else if cfg!(not(target_os = "macos")) {
                        install =
                            theme::term_button(ui, palette, "INSTALL FFMPEG", ButtonTone::Warn)
                                .clicked();
                    }
                }
                if self.job_running {
                    blocked = Some("Wait for the running job to finish.".to_string());
                }

                ui.add_space(6.0);
                if let Some(why) = blocked.as_deref() {
                    ui.label(RichText::new(why).color(palette.warn));
                }
                ui.add_enabled_ui(blocked.is_none(), |ui| {
                    start =
                        theme::term_button(ui, palette, "START EXPORT", ButtonTone::Cta).clicked();
                });
            });

        if browse {
            self.spawn_pick_folder(rt, ctx, FolderPickTarget::ExportOut, &dialog.settings.out);
        }
        if install {
            self.installing_tool = Some("ffmpeg");
            self.push_log("Downloading ffmpeg into shared/tools/...");
            let (dir, tx, ctx) = (paths.tools_dir(), self.tx.clone(), ctx.clone());
            rt.spawn(async move {
                let _ = tx.send(match install_ffmpeg_tool(&dir).await {
                    Ok(path) => ArchiveBgEvent::ToolInstalled {
                        tool: "ffmpeg",
                        path,
                    },
                    Err(e) => ArchiveBgEvent::OpError(e.to_string()),
                });
                ctx.request_repaint();
            });
        }
        if start {
            self.spawn_export(rt, ctx, dialog.source.clone(), dialog.job(ffmpeg));
            actions.push(ArchiveAction::Toast(
                ToastTone::Focus,
                "Map export started".into(),
            ));
            return;
        }
        if !open {
            return;
        }
        Self::keep_estimate_current(&mut dialog, rt, ctx, &self.tx);
        self.export = Some(dialog);
        if find {
            self.find_changed_area(rt, ctx);
        }
    }

    fn spawn_export(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        source: MapSource,
        job: ExportJob,
    ) {
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel_flag = Some(Arc::clone(&cancel));
        self.pause_flag = None;
        self.job_paused = false;
        self.job_running = true;
        self.job_done_items = 0;
        self.job_total_items = 1;
        self.job_progress = 0.0;
        self.job_label = "Export: starting...".into();
        self.push_log(format!("Map export into {}", job.out.display()));

        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        rt.spawn_blocking(move || {
            // A panic must still end the job.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let r = source.open()?;
                export(&r, &job, &cancel, |p| {
                    let _ = tx.send(ArchiveBgEvent::ExportProgress(p));
                    ctx.request_repaint();
                })
                .map_err(|e| e.to_string())
            }))
            .unwrap_or_else(|_| Err("the export stopped unexpectedly".into()));
            let _ = tx.send(ArchiveBgEvent::ExportFinished(result));
            ctx.request_repaint();
        });
    }
}
