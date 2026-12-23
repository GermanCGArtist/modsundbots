//! Progress of a "Build full map" run: counts, time left and the day being read.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText};
use mub_archive::{IngestProgress, MapCell};

use mub_ui::theme::Palette;

/// Time left is judged by the speed over this long, as early days are much slower.
const WINDOW: Duration = Duration::from_secs(120);
/// Too little history to give a time.
const MIN_HISTORY: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CellState {
    Unchanged,
    Waiting,
    Read,
}

pub(super) struct MapBuild {
    pub repo_id: String,
    planning: Option<(usize, usize)>,
    planned: bool,
    /// Days that were on the map before this run, days to add, and days added.
    mapped: usize,
    days: usize,
    done: usize,
    /// Region files this run reads, and how many are read.
    regions: u64,
    regions_done: u64,
    day: Option<String>,
    day_changed: usize,
    day_read: usize,
    cells: BTreeMap<String, BTreeMap<(i32, i32), CellState>>,
    /// `(when, work done)`, oldest first.
    samples: VecDeque<(Instant, u64)>,
    paused: bool,
    pub view_refreshed: Option<Instant>,
}

impl MapBuild {
    pub(super) fn new(repo_id: String) -> Self {
        Self {
            repo_id,
            planning: None,
            planned: false,
            mapped: 0,
            days: 0,
            done: 0,
            regions: 0,
            regions_done: 0,
            day: None,
            day_changed: 0,
            day_read: 0,
            cells: BTreeMap::new(),
            samples: VecDeque::new(),
            paused: false,
            view_refreshed: None,
        }
    }

    /// Work is counted in region files; in days if no region has to be read.
    fn work(&self) -> (u64, u64) {
        if self.regions > 0 {
            (self.regions_done, self.regions)
        } else {
            (self.done as u64, self.days as u64)
        }
    }

    fn sample(&mut self, now: Instant) {
        let done = self.work().0;
        self.samples.push_back((now, done));
        // Keep one sample that is at least as old as the window.
        while self.samples.len() > 2 && now.duration_since(self.samples[1].0) >= WINDOW {
            self.samples.pop_front();
        }
    }

    pub(super) fn apply(&mut self, progress: &IngestProgress, now: Instant) {
        match progress {
            IngestProgress::Planning { checked, total } => {
                self.planning = Some((*checked, *total));
            }
            IngestProgress::Planned {
                mapped,
                days,
                regions,
            } => {
                self.planning = None;
                self.planned = true;
                self.mapped = *mapped;
                self.days = *days;
                self.regions = *regions;
                self.sample(now);
            }
            IngestProgress::DayStart {
                snapshot,
                unchanged,
                changed,
                ..
            } => {
                self.day = Some(snapshot.clone());
                self.day_changed = changed.len();
                self.day_read = 0;
                self.cells.clear();
                for (cells, state) in [
                    (unchanged, CellState::Unchanged),
                    (changed, CellState::Waiting),
                ] {
                    for cell in cells {
                        self.set(cell, state);
                    }
                }
            }
            IngestProgress::Regions(cells) => {
                for cell in cells {
                    self.set(cell, CellState::Read);
                }
                self.day_read += cells.len();
                self.regions_done = (self.regions_done + cells.len() as u64).min(self.regions);
                self.sample(now);
            }
            IngestProgress::Day(_) => {
                self.done += 1;
                self.days = self.days.max(self.done);
                self.sample(now);
            }
            IngestProgress::Paused => {
                self.paused = true;
                self.samples.clear();
            }
            IngestProgress::Resumed => {
                self.paused = false;
                self.sample(now);
            }
        }
    }

    fn set(&mut self, cell: &MapCell, state: CellState) {
        self.cells
            .entry(cell.dim.clone())
            .or_default()
            .insert((cell.x, cell.z), state);
    }

    pub(super) fn fraction(&self) -> f32 {
        let (done, total) = self.work();
        if !self.planned || total == 0 {
            0.0
        } else {
            (done as f32 / total as f32).clamp(0.0, 1.0)
        }
    }

    pub(super) fn eta(&self, now: Instant) -> Option<Duration> {
        let &(since, before) = self.samples.front()?;
        let (done, total) = self.work();
        let elapsed = now.duration_since(since);
        let gained = done.checked_sub(before)?;
        if self.paused || elapsed < MIN_HISTORY || gained == 0 {
            return None;
        }
        let left = total.saturating_sub(done) as f64;
        Some(Duration::from_secs_f64(
            elapsed.as_secs_f64() * left / gained as f64,
        ))
    }

    /// Days on the map, out of what this repository will have.
    pub(super) fn days_on_map(&self) -> (usize, usize) {
        (self.mapped + self.done, self.mapped + self.days)
    }

    pub(super) fn title(&self) -> String {
        if !self.planned {
            "Building the map: checking which backups are left".into()
        } else if self.mapped > 0 {
            format!(
                "Continuing the map build ({} day(s) were already done)",
                self.mapped
            )
        } else {
            "Building the map from Soho backups".into()
        }
    }

    /// `pause_asked`: PAUSE was pressed, which takes hold once the current batch is saved.
    pub(super) fn overall_text(&self, now: Instant, pause_asked: bool) -> String {
        if !self.planned {
            return match self.planning {
                Some((checked, total)) => format!("checked {checked}/{total} backups"),
                None => "opening the repository".into(),
            };
        }
        let (on_map, total) = self.days_on_map();
        let time = if self.paused {
            "paused".to_string()
        } else if pause_asked {
            "pausing after this batch".to_string()
        } else {
            match self.eta(now) {
                Some(left) => format!("about {} left", fmt_left(left)),
                None => "estimating time left".into(),
            }
        };
        format!(
            "{on_map}/{total} days on the map · {}% of this run · {time}",
            (self.fraction() * 100.0).floor() as u32
        )
    }

    /// Label, fraction and detail of the day being read.
    pub(super) fn day_bar(&self) -> Option<(String, f32, String)> {
        let day = self.day.as_ref()?;
        let (fraction, detail) = if self.day_changed == 0 {
            (1.0, "no region changed".to_string())
        } else {
            (
                (self.day_read as f32 / self.day_changed as f32).min(1.0),
                format!(
                    "{}/{} changed regions read",
                    self.day_read, self.day_changed
                ),
            )
        };
        Some((format!("READING {day}"), fraction, detail))
    }

    /// One square per region of the day being read, per dimension.
    pub(super) fn draw_regions(&self, ui: &mut egui::Ui, palette: &Palette) {
        if self.cells.is_empty() {
            return;
        }
        ui.horizontal_wrapped(|ui| {
            for (dim, cells) in &self.cells {
                let xs = cells.keys().map(|c| c.0);
                let zs = cells.keys().map(|c| c.1);
                let (Some(x0), Some(x1)) = (xs.clone().min(), xs.max()) else {
                    continue;
                };
                let (Some(z0), Some(z1)) = (zs.clone().min(), zs.max()) else {
                    continue;
                };
                let width = (x1 - x0 + 1) as f32;
                let height = (z1 - z0 + 1) as f32;
                let size = (220.0 / width).min(120.0 / height).clamp(1.0, 7.0);
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new(dim.trim_start_matches("minecraft:"))
                            .monospace()
                            .size(10.0)
                            .color(palette.ink_muted),
                    );
                    let (rect, _) = ui.allocate_exact_size(
                        egui::vec2(width * size, height * size),
                        egui::Sense::hover(),
                    );
                    let gap = if size >= 3.0 { 1.0 } else { 0.0 };
                    for (&(x, z), state) in cells {
                        let min =
                            rect.min + egui::vec2((x - x0) as f32 * size, (z - z0) as f32 * size);
                        let colour = match state {
                            CellState::Unchanged => palette.border_hi,
                            CellState::Waiting => palette.warn,
                            CellState::Read => palette.mr,
                        };
                        ui.painter().rect_filled(
                            egui::Rect::from_min_size(min, egui::Vec2::splat(size - gap)),
                            0.0,
                            colour,
                        );
                    }
                });
                ui.add_space(12.0);
            }
            ui.vertical(|ui| {
                for (colour, text) in [
                    (palette.mr, "read"),
                    (palette.warn, "waiting"),
                    (palette.border_hi, "unchanged"),
                ] {
                    ui.label(
                        RichText::new(format!("■ {text}"))
                            .monospace()
                            .size(10.0)
                            .color(colour),
                    );
                }
            });
        });
    }
}

fn fmt_left(left: Duration) -> String {
    let secs = left.as_secs();
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m {:02}s", secs / 60, secs % 60),
        _ => format!("{}h {:02}m", secs / 3600, secs % 3600 / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(x: i32) -> MapCell {
        MapCell {
            dim: "minecraft:overworld".into(),
            x,
            z: 0,
        }
    }

    #[test]
    fn counts_and_time_left() {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let mut build = MapBuild::new("repo".into());
        build.apply(
            &IngestProgress::Planned {
                mapped: 300,
                days: 14,
                regions: 100,
            },
            start,
        );
        // A resumed run starts at what is already on the map, not at 99%.
        assert_eq!(build.days_on_map(), (300, 314));
        assert_eq!(build.fraction(), 0.0);
        assert_eq!(build.eta(at(30)), None);

        build.apply(
            &IngestProgress::Regions((0..25).map(cell).collect()),
            at(20),
        );
        assert_eq!(build.fraction(), 0.25);
        assert_eq!(build.eta(at(20)), Some(Duration::from_secs(60)));

        build.apply(&IngestProgress::Paused, at(21));
        assert_eq!(build.eta(at(40)), None);
        // The pause does not count as slow work.
        build.apply(&IngestProgress::Resumed, at(1000));
        build.apply(
            &IngestProgress::Regions((25..50).map(cell).collect()),
            at(1020),
        );
        assert_eq!(build.eta(at(1020)), Some(Duration::from_secs(40)));
    }

    #[test]
    fn time_left_text() {
        assert_eq!(fmt_left(Duration::from_secs(42)), "42s");
        assert_eq!(fmt_left(Duration::from_secs(750)), "12m 30s");
        assert_eq!(fmt_left(Duration::from_secs(3900)), "1h 05m");
    }
}
