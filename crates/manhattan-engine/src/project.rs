//! Manhattan project schema, section splitting (`ChunkGrid.split`), and section work resolution.

use crate::work::Box3;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionSpec {
    pub chunk_key: String,
    pub cx: i32,
    pub cz: i32,
    pub center_x: i32,
    pub center_z: i32,
    pub bounds: Box3,
}

impl SectionSpec {
    pub fn to_wire_json(&self) -> Value {
        json!({
            "chunkKey": self.chunk_key,
            "cx": self.cx,
            "cz": self.cz,
            "centerX": self.center_x,
            "centerZ": self.center_z,
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Places {
    #[serde(default)]
    pub areas: HashMap<String, Vec<[i32; 6]>>,
    #[serde(default)]
    pub protected_areas: HashMap<String, Vec<[i32; 6]>>,
    /// Boxes whose chests hold the bots' tools and food.
    #[serde(default)]
    pub supply_areas: Vec<[i32; 6]>,
    #[serde(default)]
    pub extra_tool_chests: Vec<[i32; 3]>,
    /// Where worn tools go back.
    #[serde(default)]
    pub return_chest: Option<[i32; 3]>,
    #[serde(default)]
    pub extra_return_chests: Vec<[i32; 3]>,
    #[serde(default)]
    pub return_areas: Vec<[i32; 6]>,
    /// Where dug blocks and other loot go.
    #[serde(default)]
    pub dump_chest: Option<[i32; 3]>,
    #[serde(default)]
    pub extra_dump_chests: Vec<[i32; 3]>,
    #[serde(default)]
    pub dump_areas: Vec<[i32; 6]>,
    /// Blocks for pillars and plugs.
    #[serde(default)]
    pub extra_scaffold_chests: Vec<[i32; 3]>,
    #[serde(default)]
    pub scaffold_areas: Vec<[i32; 6]>,
    #[serde(default)]
    pub material_chests: Vec<[i32; 3]>,
    #[serde(default)]
    pub material_areas: Vec<[i32; 6]>,
    #[serde(default)]
    pub bed: Option<[i32; 3]>,
    #[serde(default)]
    pub bed_pool: Vec<[i32; 3]>,
}

/// The project's survival settings the Engine follows on lease work (restock and dump trips).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Survival {
    #[serde(default = "yes")]
    pub restock_enabled: bool,
    /// Items to carry and how many: tool names stand for their kind at any tier, "food" for any food.
    #[serde(default)]
    pub want: HashMap<String, u32>,
    /// Blocks to keep (never dumped) and top up from the scaffold chests.
    #[serde(default)]
    pub keep: HashMap<String, u32>,
    #[serde(default = "yes")]
    pub dump_enabled: bool,
    #[serde(default = "one")]
    pub dump_free_slots_below: u32,
    #[serde(default = "yes")]
    pub batch_base_trips: bool,
}

fn yes() -> bool {
    true
}

fn one() -> u32 {
    1
}

impl Default for Survival {
    fn default() -> Self {
        Self {
            restock_enabled: true,
            want: HashMap::new(),
            keep: HashMap::new(),
            dump_enabled: true,
            dump_free_slots_below: 1,
            batch_base_trips: true,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskSpec {
    pub id: String,
    #[serde(default = "default_kind")]
    pub kind: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub area_name: Option<String>,
    #[serde(default)]
    pub expand: i32,
    #[serde(default)]
    pub preserve: Vec<String>,
}

fn default_kind() -> String {
    "CLEAR_AREA".into()
}

fn default_enabled() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    #[serde(default = "default_version")]
    pub version: i32,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub world: String,
    #[serde(default)]
    pub chunk_size: i32,
    #[serde(default)]
    pub chunk_size_y: i32,
    #[serde(default)]
    pub places: Places,
    #[serde(default)]
    pub tasks: Vec<TaskSpec>,
    #[serde(default)]
    pub survival: Survival,
}

fn default_version() -> i32 {
    1
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionWork {
    pub task_id: String,
    pub kind: String,
    pub boxes: Vec<Box3>,
    pub preserve: Vec<String>,
}

/// Splits one inclusive box into horizontal XZ sections matching `ChunkGrid.split`.
pub fn split_box_sections(
    task_id: &str,
    bounds: Box3,
    size: i32,
    max_sections: Option<usize>,
) -> Result<Vec<SectionSpec>> {
    ensure!(!task_id.trim().is_empty(), "task_id cannot be empty");
    ensure!(size > 0, "chunk size must be > 0");
    let nx = (bounds.east - bounds.x) / size + 1;
    let nz = (bounds.south - bounds.z) / size + 1;
    let total = i64::from(nx) * i64::from(nz);
    if let Some(limit) = max_sections {
        if total > limit as i64 {
            bail!("Preview limited to {limit} sections. Reduce the area or increase grid size.");
        }
    }
    let mut out = Vec::with_capacity(total.min(65_536) as usize);
    for cx in 0..nx {
        for cz in 0..nz {
            let ax = bounds.x + size * cx;
            let az = bounds.z + size * cz;
            let bx = (ax + size - 1).min(bounds.east);
            let bz = (az + size - 1).min(bounds.south);
            let section_box = Box3::new(ax, bounds.y, az, bx, bounds.top, bz)?;
            out.push(SectionSpec {
                chunk_key: format!("{task_id}/{ax},{az}"),
                cx,
                cz,
                center_x: (ax + bx).div_euclid(2),
                center_z: (az + bz).div_euclid(2),
                bounds: section_box,
            });
        }
    }
    Ok(out)
}

/// Resolves a Fleet `chunkKey` (`<taskId>/<ax>,<az>[,<ay>]`) against a `Project` into concrete voxel boxes.
pub fn resolve_section_work(project: &Project, chunk_key: &str) -> Result<SectionWork> {
    let (task_id, coords) = chunk_key
        .split_once('/')
        .with_context(|| format!("invalid chunkKey '{chunk_key}'"))?;
    let parts: Vec<i32> = coords
        .split(',')
        .map(|s| s.trim().parse::<i32>())
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("invalid coordinates in chunkKey '{chunk_key}'"))?;
    ensure!(
        parts.len() == 2 || parts.len() == 3,
        "expected 2 or 3 coordinates in chunkKey '{chunk_key}'"
    );
    let ax = parts[0];
    let az = parts[1];
    let ay = parts.get(2).copied();

    let task = project
        .tasks
        .iter()
        .find(|t| t.id == task_id)
        .with_context(|| format!("unknown task '{task_id}' in project '{}'", project.id))?;
    let area_name = task
        .area_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .with_context(|| format!("task '{task_id}' has no areaName"))?;
    let raw_boxes = project
        .places
        .areas
        .get(area_name)
        .with_context(|| format!("missing area '{area_name}' for task '{task_id}'"))?;

    let size = if task_id.starts_with("phase_") {
        16
    } else if project.chunk_size > 0 {
        project.chunk_size
    } else {
        16
    };
    let (y0, y1) = match (ay, project.chunk_size_y > 0) {
        (Some(y), true) => (y, y.saturating_add(project.chunk_size_y - 1)),
        _ => (i32::MIN, i32::MAX),
    };
    let col = Box3::new(
        ax,
        y0,
        az,
        ax.saturating_add(size - 1),
        y1,
        az.saturating_add(size - 1),
    )?;

    let mut boxes = Vec::new();
    for raw in raw_boxes {
        let mut b = Box3::from_bounds(*raw);
        if task.expand != 0 {
            b = Box3::from_bounds([
                b.x - task.expand,
                b.y,
                b.z - task.expand,
                b.east + task.expand,
                b.top,
                b.south + task.expand,
            ]);
        }
        if let Some(clipped) = b.intersect(&col) {
            boxes.push(clipped);
        }
    }
    ensure!(
        !boxes.is_empty(),
        "chunkKey '{chunk_key}' does not overlap area '{area_name}'"
    );
    Ok(SectionWork {
        task_id: task.id.clone(),
        kind: task.kind.clone(),
        boxes,
        preserve: task.preserve.clone(),
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_survival_and_every_place_list() {
        let p: super::Project = serde_json::from_str(r#"{"places":{"areas":{},"supplyAreas":[[1,2,3,4,5,6]],
            "extraToolChests":[[7,8,9]],"dumpChest":[1,1,1],"dumpAreas":[[0,0,0,1,1,1]],"scaffoldAreas":[[2,2,2,3,3,3]],
            "returnChest":[5,5,5],"bedPool":[[9,9,9]]},"tasks":[],
            "survival":{"want":{"diamond_sword":1,"food":32},"keep":{"dirt":128},"dumpFreeSlotsBelow":2}}"#)
        .unwrap();
        assert_eq!(p.places.supply_areas, vec![[1, 2, 3, 4, 5, 6]]);
        assert_eq!(p.places.extra_tool_chests, vec![[7, 8, 9]]);
        assert_eq!(p.places.dump_chest, Some([1, 1, 1]));
        assert_eq!(p.survival.want["food"], 32);
        assert_eq!(p.survival.keep["dirt"], 128);
        assert_eq!(p.survival.dump_free_slots_below, 2);
        assert!(p.survival.restock_enabled && p.survival.batch_base_trips);
    }

    use super::*;

    #[test]
    fn split_matches_studio_and_resolves() {
        let bounds = Box3::new(0, 64, 0, 47, 66, 47).unwrap();
        let sections = split_box_sections("clear", bounds, 16, Some(4096)).unwrap();
        assert_eq!(sections.len(), 9);
        assert_eq!(sections[8].chunk_key, "clear/32,32");
        assert_eq!(sections[8].center_x, 39);

        let project: Project = serde_json::from_str(
            r#"{
              "version":1,"id":"rust_clear","name":"Clear","chunkSize":16,"chunkSizeY":0,
              "places":{"areas":{"excavation":[[0,64,0,47,66,47]]}},
              "tasks":[{"id":"clear","kind":"CLEAR_AREA","enabled":true,"areaName":"excavation"}]
            }"#,
        )
        .unwrap();
        let work = resolve_section_work(&project, "clear/32,32").unwrap();
        assert_eq!(work.kind, "CLEAR_AREA");
        assert_eq!(work.boxes, vec![Box3::new(32, 64, 32, 47, 66, 47).unwrap()]);
    }

    #[test]
    fn negative_partial_section_and_y_band() {
        let bounds = Box3::from_bounds([0, 69, 0, -16, 64, -1]);
        let sections = split_box_sections("clear", bounds, 16, Some(4096)).unwrap();
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].center_x, -9);
        assert_eq!(sections[1].center_z, -1);

        let project: Project = serde_json::from_str(
            r#"{
              "id":"p","chunkSize":16,"chunkSizeY":2,
              "places":{"areas":{"pit":[[-16,64,-1,0,69,0]]}},
              "tasks":[{"id":"clear","kind":"CLEAR_AREA","areaName":"pit"}]
            }"#,
        )
        .unwrap();
        let work = resolve_section_work(&project, "clear/0,-1,66").unwrap();
        assert_eq!(work.boxes, vec![Box3::new(0, 66, -1, 0, 67, 0).unwrap()]);
    }
}
