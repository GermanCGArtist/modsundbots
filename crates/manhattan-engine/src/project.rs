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
    /// The main tool and food chest (the extra ones are its overflow).
    #[serde(default)]
    pub tool_chest: Option<[i32; 3]>,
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
    pub scaffold_chest: Option<[i32; 3]>,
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
    pub extra_beds: Vec<[i32; 3]>,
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
    /// Sleep through the night in a base bed (the project's `sleepEnabled`).
    #[serde(default = "yes")]
    pub sleep_enabled: bool,
    /// Return worn tools to return chests.
    #[serde(default = "yes")]
    pub return_tools: bool,
    /// Automatically equip best armor from inventory.
    #[serde(default = "yes")]
    pub auto_armor: bool,
    /// Walk over dropped items after breaking/mining blocks.
    #[serde(default = "yes")]
    pub pickup_drops: bool,
    /// The same switch as the client writes it (`pickupEnabled`): off in either means off.
    #[serde(default = "yes")]
    pub pickup_enabled: bool,
    /// Escape 1x1 pits, lava, and drowning shafts automatically.
    #[serde(default = "yes")]
    pub escape_enabled: bool,
    /// Route long trips along Harlem named roads when available.
    #[serde(default = "yes")]
    pub use_harlem_roads: bool,
    /// Minimum remaining tool durability before swapping/returning.
    #[serde(default = "default_min_durability")]
    pub min_tool_durability: u32,
}

fn default_min_durability() -> u32 {
    12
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
            sleep_enabled: true,
            return_tools: true,
            auto_armor: true,
            pickup_drops: true,
            pickup_enabled: true,
            escape_enabled: true,
            use_harlem_roads: true,
            min_tool_durability: default_min_durability(),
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
    pub block: Option<String>,
    #[serde(default = "default_layers")]
    pub layers: i32,
    #[serde(default)]
    pub placement: Option<String>,
    #[serde(default = "default_schem_mode")]
    pub schem_mode: String,
    #[serde(default = "default_schem_missing")]
    pub schem_missing: String,
    #[serde(default)]
    pub preserve: Vec<String>,
    #[serde(default)]
    pub mine_blocks: Vec<String>,
    #[serde(default)]
    pub collect_scaffold_after: bool,
    #[serde(default)]
    pub pickup_after: bool,
    #[serde(default)]
    pub dump_after: bool,
    #[serde(default)]
    pub tree_zone_diameter: Option<i32>,
    #[serde(default)]
    pub script_path: Option<String>,
    #[serde(default)]
    pub inline_script: Option<String>,
    #[serde(default)]
    pub params: HashMap<String, Value>,
}

fn default_layers() -> i32 {
    3
}

fn default_schem_mode() -> String {
    "add".into()
}

fn default_schem_missing() -> String {
    "skip".into()
}

fn default_kind() -> String {
    "CLEAR_AREA".into()
}

fn default_enabled() -> bool {
    true
}

fn none_transform() -> String {
    "NONE".into()
}

/// One sub-region's own place and turn inside an embedded schematic.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmbeddedSubRegion {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub pos: [i32; 3],
    #[serde(default = "none_transform")]
    pub rotation: String,
    #[serde(default = "none_transform")]
    pub mirror: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

/// A Litematica placement sent along with a Fleet job (`Project.EmbeddedSchematic` in the client).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmbeddedSchematic {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub file_name: Option<String>,
    /// Key into `Project::embedded_schematic_files`.
    #[serde(default)]
    pub file_hash: Option<String>,
    #[serde(default)]
    pub origin: [i32; 3],
    #[serde(default = "none_transform")]
    pub rotation: String,
    #[serde(default = "none_transform")]
    pub mirror: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub subs: Vec<EmbeddedSubRegion>,
    #[serde(default)]
    pub data_base64: Option<String>,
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
    #[serde(default)]
    pub embedded_schematics: Vec<EmbeddedSchematic>,
    /// Base64 `.litematic` files by content hash, each sent once.
    #[serde(default)]
    pub embedded_schematic_files: HashMap<String, String>,
}

fn default_version() -> i32 {
    1
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SectionWork {
    pub task_id: String,
    pub kind: String,
    pub boxes: Vec<Box3>,
    /// The task's whole area, not cut to the section: what lies beside the section but still in the job.
    pub area_boxes: Vec<Box3>,
    pub preserve: Vec<String>,
    pub block: Option<String>,
    pub layers: i32,
    pub placement: Option<String>,
    pub schem_mode: String,
    pub schem_missing: String,
    pub mine_blocks: Vec<String>,
    pub collect_scaffold_after: bool,
    pub pickup_after: bool,
    pub dump_after: bool,
    pub tree_zone_diameter: Option<i32>,
    pub script_path: Option<String>,
    pub inline_script: Option<String>,
    pub params: HashMap<String, Value>,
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
    let kind_upper = task.kind.to_ascii_uppercase();
    let needs_area = !matches!(kind_upper.as_str(), "DUMP" | "RESTOCK" | "SCRIPT");
    let mut area_boxes: Vec<Box3> = Vec::new();
    let boxes = if kind_upper == "SCHEM_BUILD" {
        // a schematic's bounds come from its placement, not from an area: the section's whole column
        let size = if project.chunk_size > 0 {
            project.chunk_size
        } else {
            16
        };
        vec![Box3::new(
            ax,
            i32::MIN,
            az,
            ax.saturating_add(size - 1),
            i32::MAX,
            az.saturating_add(size - 1),
        )?]
    } else if !needs_area && task.area_name.as_deref().is_none_or(|s| s.is_empty()) {
        Vec::new()
    } else {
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

        let mut out = Vec::new();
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
            area_boxes.push(b);
            if let Some(clipped) = b.intersect(&col) {
                out.push(clipped);
            }
        }
        ensure!(
            !out.is_empty(),
            "chunkKey '{chunk_key}' does not overlap area '{area_name}'"
        );
        out
    };
    Ok(SectionWork {
        task_id: task.id.clone(),
        kind: task.kind.clone(),
        boxes,
        area_boxes,
        preserve: task.preserve.clone(),
        block: task.block.clone(),
        layers: task.layers,
        placement: task.placement.clone(),
        schem_mode: task.schem_mode.clone(),
        schem_missing: task.schem_missing.clone(),
        mine_blocks: task.mine_blocks.clone(),
        collect_scaffold_after: task.collect_scaffold_after,
        pickup_after: task.pickup_after,
        dump_after: task.dump_after,
        tree_zone_diameter: task.tree_zone_diameter,
        script_path: task.script_path.clone(),
        inline_script: task.inline_script.clone(),
        params: task.params.clone(),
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

    #[test]
    fn reads_the_main_chests_and_a_schematic_section() {
        let p: super::Project = serde_json::from_str(r#"{"chunkSize":32,"places":{"toolChest":[1,2,3],"scaffoldChest":[4,5,6],
            "extraBeds":[[7,8,9]]},"tasks":[{"id":"b","kind":"SCHEM_BUILD","placement":"hut"}],
            "embeddedSchematics":[{"name":"hut","fileHash":"h","origin":[10,64,-10],"rotation":"CLOCKWISE_90"}],
            "embeddedSchematicFiles":{"h":"AAAA"}}"#).unwrap();
        assert_eq!(
            (p.places.tool_chest, p.places.scaffold_chest),
            (Some([1, 2, 3]), Some([4, 5, 6]))
        );
        assert_eq!(p.places.extra_beds, vec![[7, 8, 9]]);
        let w = super::resolve_section_work(&p, "b/0,-32").unwrap();
        assert_eq!(
            (
                w.boxes[0].x,
                w.boxes[0].east,
                w.boxes[0].z,
                w.boxes[0].south
            ),
            (0, 31, -32, -1)
        );
        let s = &p.embedded_schematics[0];
        assert_eq!(
            (s.rotation.as_str(), s.mirror.as_str(), s.enabled),
            ("CLOCKWISE_90", "NONE", true)
        );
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
