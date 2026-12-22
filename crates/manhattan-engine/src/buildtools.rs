//! BuildTools module: `Escape` and `Zones` / `Avoid` helpers.
//!
//! Ported from Java `dev.buildtools.*` (`EscapeProcess`, `Zones`, `Avoid`).

use crate::protocol::Pose;
use crate::work::Box3;
use crate::world::World;

fn in_any_box(boxes: &[Box3], x: i32, y: i32, z: i32) -> bool {
    boxes
        .iter()
        .any(|b| x >= b.x && x <= b.east && y >= b.y && y <= b.top && z >= b.z && z <= b.south)
}

/// A named avoidance or safe zone (`dev.buildtools.Zones` / `Avoid`).
#[derive(Debug, Clone, Default)]
pub struct ZoneSet {
    pub avoid: Vec<Box3>,
    pub safe: Vec<Box3>,
}

impl ZoneSet {
    pub fn is_avoided(&self, x: i32, y: i32, z: i32) -> bool {
        if in_any_box(&self.safe, x, y, z) {
            return false;
        }
        in_any_box(&self.avoid, x, y, z)
    }

    pub fn add_avoid(&mut self, b: Box3) {
        self.avoid.push(b);
    }

    pub fn add_safe(&mut self, b: Box3) {
        self.safe.push(b);
    }
}

/// Escape plan for `dev.buildtools.EscapeProcess` when stuck in lava, drowning, or a 1x1 pit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscapeAction {
    /// Pillar straight up by placing a block under feet while jumping.
    PillarUp((i32, i32, i32)),
    /// Break an overhead block to create headroom to swim/climb out.
    BreakAbove((i32, i32, i32)),
    /// Move horizontally to an adjacent safer cell (out of lava/water).
    StepTo((i32, i32, i32)),
}

/// Decide the best immediate escape action from the player's current cell, if trapped.
pub fn pick_escape_action(world: &World, pose: &Pose) -> Option<EscapeAction> {
    let bx = pose.xyz[0].floor() as i32;
    let by = pose.xyz[1].floor() as i32;
    let bz = pose.xyz[2].floor() as i32;

    let in_lava = world.is_lava(bx, by, bz) || world.is_lava(bx, by + 1, bz);
    let in_water_head = world.is_water(bx, by + 1, bz);

    if in_lava || in_water_head {
        // First look for an adjacent dry standable cell at feet or +1.
        for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            for dy in [0, 1] {
                let nx = bx + dx;
                let ny = by + dy;
                let nz = bz + dz;
                if world.is_solid(nx, ny - 1, nz)
                    && world.is_passable(nx, ny, nz)
                    && world.is_passable(nx, ny + 1, nz)
                    && !world.is_lava(nx, ny, nz)
                    && !world.is_lava(nx, ny + 1, nz)
                {
                    return Some(EscapeAction::StepTo((nx, ny, nz)));
                }
            }
        }
        // Otherwise break ceiling if blocked so we can swim/pillar up.
        if world.is_solid(bx, by + 2, bz) && !world.is_unbreakable(bx, by + 2, bz) {
            return Some(EscapeAction::BreakAbove((bx, by + 2, bz)));
        }
        if !world.is_solid(bx, by + 2, bz) {
            return Some(EscapeAction::PillarUp((bx, by, bz)));
        }
    }

    // Check 1x1 pit: surrounded on all 4 horizontal sides at +1 (cannot step up out).
    let blocked_sides = [(1, 0), (-1, 0), (0, 1), (0, -1)]
        .iter()
        .filter(|(dx, dz)| {
            world.is_solid(bx + dx, by, bz + dz) && world.is_solid(bx + dx, by + 1, bz + dz)
        })
        .count();
    if blocked_sides == 4 && world.is_passable(bx, by + 2, bz) {
        return Some(EscapeAction::PillarUp((bx, by, bz)));
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry;
    use crate::world::{ChunkColumn, SectionStorage};

    fn make_world() -> World {
        let mut world = World::default();
        for cx in -1..=0 {
            for cz in -1..=0 {
                world.chunks.insert(
                    (cx, cz),
                    ChunkColumn {
                        min_y: 0,
                        sections: vec![SectionStorage::Uniform(0); 8],
                    },
                );
            }
        }
        world
    }

    #[test]
    fn escape_detects_lava_and_one_by_one_pit() {
        let mut world = make_world();
        let stone = registry::find_block_by_name("stone").unwrap().start_id;
        let lava = registry::find_block_by_name("lava").unwrap().start_id;
        world.set_block(0, 64, 0, lava);
        world.set_block(1, 63, 0, stone);
        let pose = Pose {
            xyz: [0.5, 64.0, 0.5],
            ..Default::default()
        };
        assert_eq!(
            pick_escape_action(&world, &pose),
            Some(EscapeAction::StepTo((1, 64, 0)))
        );

        let mut pit = make_world();
        for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            pit.set_block(dx, 64, dz, stone);
            pit.set_block(dx, 65, dz, stone);
        }
        assert_eq!(
            pick_escape_action(&pit, &pose),
            Some(EscapeAction::PillarUp((0, 64, 0)))
        );
    }

    #[test]
    fn zone_set_safe_overrides_avoid() {
        let mut zones = ZoneSet::default();
        zones.add_avoid(Box3::new(0, 0, 0, 10, 10, 10).unwrap());
        zones.add_safe(Box3::new(4, 4, 4, 6, 6, 6).unwrap());
        assert!(zones.is_avoided(2, 2, 2));
        assert!(!zones.is_avoided(5, 5, 5));
    }
}
