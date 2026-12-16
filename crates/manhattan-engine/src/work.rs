//! Inclusive voxel geometry and modification boundary checks, matching `dev.manhattan.jobs.Work`.

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct World {
    pub server: String,
    pub dimension: String,
}

impl World {
    pub fn new(server: impl Into<String>, dimension: impl Into<String>) -> Result<Self> {
        let server = server.into();
        let dimension = dimension.into();
        ensure!(
            !server.trim().is_empty() && !dimension.trim().is_empty(),
            "Unknown world"
        );
        Ok(Self { server, dimension })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Box3 {
    pub x: i32,
    pub y: i32,
    pub z: i32,
    pub east: i32,
    pub top: i32,
    pub south: i32,
}

impl Box3 {
    pub fn new(x: i32, y: i32, z: i32, east: i32, top: i32, south: i32) -> Result<Self> {
        ensure!(x <= east && y <= top && z <= south, "Inverted selection");
        Ok(Self {
            x,
            y,
            z,
            east,
            top,
            south,
        })
    }

    pub fn from_bounds(b: [i32; 6]) -> Self {
        Self {
            x: b[0].min(b[3]),
            y: b[1].min(b[4]),
            z: b[2].min(b[5]),
            east: b[0].max(b[3]),
            top: b[1].max(b[4]),
            south: b[2].max(b[5]),
        }
    }

    pub fn bounds(&self) -> [i32; 6] {
        [self.x, self.y, self.z, self.east, self.top, self.south]
    }

    pub fn covers(&self, a: i32, b: i32, c: i32) -> bool {
        self.x <= a
            && a <= self.east
            && self.y <= b
            && b <= self.top
            && self.z <= c
            && c <= self.south
    }

    pub fn overlaps_xz(&self, other: &Self) -> bool {
        self.x <= other.east
            && other.x <= self.east
            && self.z <= other.south
            && other.z <= self.south
    }

    pub fn intersect(&self, other: &Self) -> Option<Self> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let z = self.z.max(other.z);
        let east = self.east.min(other.east);
        let top = self.top.min(other.top);
        let south = self.south.min(other.south);
        (x <= east && y <= top && z <= south).then_some(Self {
            x,
            y,
            z,
            east,
            top,
            south,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Action {
    Break,
    Place,
    Fluid,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Lock {
    pub world: World,
    pub footprint: Box3,
}

impl Lock {
    pub fn protects(&self, here: &World, x: i32, z: i32) -> bool {
        &self.world == here
            && self.footprint.x <= x
            && x <= self.footprint.east
            && self.footprint.z <= z
            && z <= self.footprint.south
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assignment {
    pub world: World,
    pub id: String,
    pub revision: i64,
    pub expires_ms: i64,
    pub actions: HashSet<Action>,
    pub allowed: Vec<Box3>,
    pub excluded: Vec<Box3>,
}

impl Assignment {
    #[allow(clippy::too_many_arguments)]
    pub fn permits(
        &self,
        here: &World,
        active: &str,
        epoch: i64,
        now_ms: i64,
        action: Action,
        x: i32,
        y: i32,
        z: i32,
        locks: &[Lock],
    ) -> bool {
        &self.world == here
            && self.id == active
            && self.revision == epoch
            && now_ms < self.expires_ms
            && self.actions.contains(&action)
            && !locks.iter().any(|l| l.protects(here, x, z))
            && !self.excluded.iter().any(|b| b.covers(x, y, z))
            && self.allowed.iter().any(|b| b.covers(x, y, z))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Tile {
    pub x: i32,
    pub z: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub position: Tile,
    pub pieces: Vec<Box3>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Phase {
    pub position: Tile,
    pub chunks: Vec<Chunk>,
}

impl Phase {
    pub fn overlaps(&self, other: &Self) -> bool {
        for a in &self.chunks {
            for b in &other.chunks {
                if a.position == b.position {
                    for u in &a.pieces {
                        for v in &b.pieces {
                            if u.overlaps_xz(v) {
                                return true;
                            }
                        }
                    }
                }
            }
        }
        false
    }
}

/// Subtract `b` from `a` as disjoint slabs, preserving holes in irregular selections.
pub fn subtract(a: Box3, b: Box3, out: &mut Vec<Box3>) {
    if !a.overlaps_xz(&b) || a.y > b.top || a.top < b.y {
        out.push(a);
        return;
    }
    let x = a.x.max(b.x);
    let z = a.z.max(b.z);
    let e = a.east.min(b.east);
    let s = a.south.min(b.south);
    if a.x < x {
        out.push(Box3 {
            x: a.x,
            y: a.y,
            z: a.z,
            east: x - 1,
            top: a.top,
            south: a.south,
        });
    }
    if e < a.east {
        out.push(Box3 {
            x: e + 1,
            y: a.y,
            z: a.z,
            east: a.east,
            top: a.top,
            south: a.south,
        });
    }
    if a.z < z {
        out.push(Box3 {
            x,
            y: a.y,
            z: a.z,
            east: e,
            top: a.top,
            south: z - 1,
        });
    }
    if s < a.south {
        out.push(Box3 {
            x,
            y: a.y,
            z: s + 1,
            east: e,
            top: a.top,
            south: a.south,
        });
    }
    if a.y < b.y {
        out.push(Box3 {
            x,
            y: a.y,
            z,
            east: e,
            top: b.y - 1,
            south: s,
        });
    }
    if b.top < a.top {
        out.push(Box3 {
            x,
            y: b.top + 1,
            z,
            east: e,
            top: a.top,
            south: s,
        });
    }
}

pub fn plan(boxes: &[Box3], exclusions: &[Box3], width: i32, depth: i32) -> Result<Vec<Phase>> {
    if width < 1 || depth < 1 {
        bail!("Invalid phase size");
    }
    let mut chunk_idx: HashMap<Tile, usize> = HashMap::new();
    let mut chunks: Vec<(Tile, Vec<Box3>)> = Vec::new();
    for &b in boxes {
        for cz in (b.z >> 4)..=(b.south >> 4) {
            for cx in (b.x >> 4)..=(b.east >> 4) {
                let tile = Tile { x: cx, z: cz };
                let idx = match chunk_idx.get(&tile) {
                    Some(&i) => i,
                    None => {
                        ensure!(chunks.len() < 262_144, "Selection too large");
                        let i = chunks.len();
                        chunk_idx.insert(tile, i);
                        chunks.push((tile, Vec::new()));
                        i
                    }
                };
                let mut pieces = vec![Box3 {
                    x: b.x.max(cx * 16),
                    y: b.y,
                    z: b.z.max(cz * 16),
                    east: b.east.min(cx * 16 + 15),
                    top: b.top,
                    south: b.south.min(cz * 16 + 15),
                }];
                let existing = chunks[idx].1.clone();
                for cuts in [exclusions, existing.as_slice()] {
                    for &cut in cuts {
                        let mut next = Vec::new();
                        for piece in pieces {
                            subtract(piece, cut, &mut next);
                        }
                        pieces = next;
                    }
                }
                chunks[idx].1.extend(pieces);
            }
        }
    }
    let mut group_idx: HashMap<Tile, usize> = HashMap::new();
    let mut groups: Vec<(Tile, Vec<Chunk>)> = Vec::new();
    for (tile, parts) in chunks {
        if parts.is_empty() {
            continue;
        }
        let pos = Tile {
            x: tile.x.div_euclid(width),
            z: tile.z.div_euclid(depth),
        };
        let idx = match group_idx.get(&pos) {
            Some(&i) => i,
            None => {
                let i = groups.len();
                group_idx.insert(pos, i);
                groups.push((pos, Vec::new()));
                i
            }
        };
        groups[idx].1.push(Chunk {
            position: tile,
            pieces: parts,
        });
    }
    Ok(groups
        .into_iter()
        .map(|(position, chunks)| Phase { position, chunks })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subtract_hole_and_plan() {
        let outer = Box3::new(-16, 60, -16, 15, 65, 15).unwrap();
        let hole = Box3::new(-4, 62, -4, 3, 63, 3).unwrap();
        let phases = plan(&[outer], &[hole], 2, 2).unwrap();
        assert_eq!(phases.len(), 4);
        assert!(phases[0].overlaps(&phases[0]));
        assert!(!phases[0].overlaps(&phases[1]));

        let all_pieces: Vec<Box3> = phases
            .iter()
            .flat_map(|p| p.chunks.iter())
            .flat_map(|c| c.pieces.iter().copied())
            .collect();
        for y in 60..=65 {
            for z in -16..=15 {
                for x in -16..=15 {
                    let count = all_pieces.iter().filter(|b| b.covers(x, y, z)).count();
                    let expected = usize::from(!hole.covers(x, y, z));
                    assert_eq!(count, expected, "mismatch at {x},{y},{z}");
                }
            }
        }
    }

    #[test]
    fn assignment_permits_and_locks() {
        let w = World::new("local", "minecraft:overworld").unwrap();
        let other_w = World::new("local", "minecraft:the_nether").unwrap();
        let allowed = vec![Box3::new(0, -60, 0, 15, -58, 15).unwrap()];
        let excluded = vec![Box3::new(4, -60, 4, 5, -58, 5).unwrap()];
        let locks = vec![Lock {
            world: w.clone(),
            footprint: Box3::new(10, 0, 10, 12, 1, 12).unwrap(),
        }];
        let a = Assignment {
            world: w.clone(),
            id: "clear/0,0".into(),
            revision: 3,
            expires_ms: 1000,
            actions: [Action::Break].into_iter().collect(),
            allowed,
            excluded,
        };
        assert!(a.permits(&w, "clear/0,0", 3, 500, Action::Break, 1, -59, 1, &locks));
        assert!(!a.permits(&w, "clear/0,0", 3, 500, Action::Place, 1, -59, 1, &locks));
        assert!(!a.permits(&w, "clear/0,0", 3, 1000, Action::Break, 1, -59, 1, &locks));
        assert!(!a.permits(&w, "clear/0,0", 2, 500, Action::Break, 1, -59, 1, &locks));
        assert!(!a.permits(&w, "clear/0,0", 3, 500, Action::Break, 4, -59, 4, &locks));
        assert!(!a.permits(&w, "clear/0,0", 3, 500, Action::Break, 11, -59, 11, &locks));
        assert!(!a.permits(
            &other_w,
            "clear/0,0",
            3,
            500,
            Action::Break,
            1,
            -59,
            1,
            &locks
        ));
    }
}
