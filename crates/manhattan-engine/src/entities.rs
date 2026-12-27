//! Entity tracking and self air-supply tracking from MC 26.3 Play packets.

use crate::registry::{EntityKind, entity_info};
use crate::wire::{
    num, read_bytes, read_f64, read_i16, read_i32, read_u8, read_varint_i32, read_varlong_u64,
};
use anyhow::Result;
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct TrackedEntity {
    pub id: i32,
    #[allow(dead_code)]
    pub type_id: u32,
    #[allow(dead_code)]
    pub name: &'static str,
    pub is_item: bool,
    pub is_hostile: bool,
    pub xyz: [f64; 3],
}

/// Swims in a pond and is nobody's pet (axolotls, turtles and dolphins may be).
pub fn is_fish(name: &str) -> bool {
    matches!(
        name,
        "salmon" | "cod" | "tropical_fish" | "pufferfish" | "squid" | "glow_squid"
    )
}

/// Harmless mobs that monsters ride. (A baby zombie on a chicken stayed where it was first seen, 50 blocks off, and beat a
/// bot to death that never hit back.)
const MOUNTS: [&str; 7] = [
    "chicken",
    "horse",
    "skeleton_horse",
    "camel",
    "nautilus",
    "strider",
    "pig",
];

#[derive(Default, Debug)]
pub struct EntityTracker {
    pub by_id: HashMap<i32, TrackedEntity>,
    /// Who rides whom (vehicle, its passengers).
    riders: HashMap<i32, Vec<i32>>,
}

impl EntityTracker {
    pub fn clear(&mut self) {
        self.by_id.clear();
        self.riders.clear();
    }

    pub fn apply_set_passengers(&mut self, mut b: &[u8]) -> Result<()> {
        let vehicle = read_varint_i32(&mut b)?;
        let mut on = Vec::new();
        for _ in 0..num(&mut b)? {
            on.push(read_varint_i32(&mut b)?);
        }
        if on.is_empty() {
            self.riders.remove(&vehicle);
        } else {
            self.riders.insert(vehicle, on);
            self.carry(vehicle);
        }
        Ok(())
    }

    /// The server sends no moves for a mob that rides another: it goes where that one goes. (A skeleton on a spider
    /// stayed where it was first seen, and a bot hit the air there for 4 minutes while it was shot: defend_work.)
    fn carry(&mut self, vehicle: i32) {
        let Some([x, y, z]) = self.by_id.get(&vehicle).map(|v| v.xyz) else {
            return;
        };
        for id in self.riders.get(&vehicle).into_iter().flatten() {
            if let Some(e) = self.by_id.get_mut(id) {
                e.xyz = [x, y + 0.5, z];
            }
        }
    }

    pub fn apply_add_entity(&mut self, mut b: &[u8]) -> Result<()> {
        let id = read_varint_i32(&mut b)?;
        let _uuid = read_bytes(&mut b, 16)?;
        let type_id = num(&mut b)? as u32;
        let x = read_f64(&mut b)?;
        let y = read_f64(&mut b)?;
        let z = read_f64(&mut b)?;
        let info = entity_info(type_id);
        let (name, is_item, is_hostile) = match info {
            Some(ei) => (
                ei.name,
                ei.kind == EntityKind::Item,
                ei.kind == EntityKind::Hostile,
            ),
            None => ("unknown", false, false),
        };
        // falling blocks too: a clear step must not end while sand it loosened is still in the air
        // and fish: the server puts no block where one swims
        // and what a monster rides, harmless itself: only the mount's moves are sent (see carry)
        if is_item
            || is_hostile
            || name == "falling_block"
            || is_fish(name)
            || MOUNTS.contains(&name)
        {
            self.by_id.insert(
                id,
                TrackedEntity {
                    id,
                    type_id,
                    name,
                    is_item,
                    is_hostile,
                    xyz: [x, y, z],
                },
            );
        }
        Ok(())
    }

    pub fn apply_remove_entities(&mut self, mut b: &[u8]) -> Result<()> {
        let count = num(&mut b)?;
        for _ in 0..count {
            let id = read_varint_i32(&mut b)?;
            self.by_id.remove(&id);
            self.riders.remove(&id);
        }
        Ok(())
    }

    pub fn apply_take_item_entity(&mut self, mut b: &[u8]) -> Result<()> {
        let item_id = read_varint_i32(&mut b)?;
        self.by_id.remove(&item_id);
        Ok(())
    }

    pub fn apply_move_entity(&mut self, mut b: &[u8]) -> Result<()> {
        let id = read_varint_i32(&mut b)?;
        let Some(ent) = self.by_id.get_mut(&id) else {
            return Ok(());
        };
        let props = num(&mut b)?;
        let step_count = props >> 1;
        if step_count == 0 {
            let dx = f64::from(read_i16(&mut b)?) / 4096.0;
            let dy = f64::from(read_i16(&mut b)?) / 4096.0;
            let dz = f64::from(read_i16(&mut b)?) / 4096.0;
            ent.xyz[0] += dx;
            ent.xyz[1] += dy;
            ent.xyz[2] += dz;
        } else {
            for _ in 0..step_count {
                let _tick_offset = num(&mut b)?;
                let dx = f64::from(read_i16(&mut b)?) / 4096.0;
                let dy = f64::from(read_i16(&mut b)?) / 4096.0;
                let dz = f64::from(read_i16(&mut b)?) / 4096.0;
                ent.xyz[0] += dx;
                ent.xyz[1] += dy;
                ent.xyz[2] += dz;
            }
        }
        self.carry(id);
        Ok(())
    }

    pub fn apply_position_sync(&mut self, mut b: &[u8]) -> Result<()> {
        let id = read_varint_i32(&mut b)?;
        let Some(ent) = self.by_id.get_mut(&id) else {
            return Ok(());
        };
        let path_type = num(&mut b)?;
        if path_type == 0 {
            let x = read_f64(&mut b)?;
            let y = read_f64(&mut b)?;
            let z = read_f64(&mut b)?;
            ent.xyz = [x, y, z];
        } else if path_type == 1 {
            let len = num(&mut b)?;
            for _ in 0..len {
                let x = read_f64(&mut b)?;
                let y = read_f64(&mut b)?;
                let z = read_f64(&mut b)?;
                let _tick = num(&mut b)?;
                ent.xyz = [x, y, z];
            }
        }
        self.carry(id);
        Ok(())
    }

    pub fn apply_teleport_entity(&mut self, mut b: &[u8]) -> Result<()> {
        let id = read_varint_i32(&mut b)?;
        let Some(ent) = self.by_id.get_mut(&id) else {
            return Ok(());
        };
        let x = read_f64(&mut b)?;
        let y = read_f64(&mut b)?;
        let z = read_f64(&mut b)?;
        let _vx = read_f64(&mut b)?;
        let _vy = read_f64(&mut b)?;
        let _vz = read_f64(&mut b)?;
        let _yaw = read_bytes(&mut b, 4)?;
        let _pitch = read_bytes(&mut b, 4)?;
        let flags = if b.len() >= 4 { read_i32(&mut b)? } else { 0 };
        ent.xyz[0] = if (flags & 1) != 0 { ent.xyz[0] + x } else { x };
        ent.xyz[1] = if (flags & 2) != 0 { ent.xyz[1] + y } else { y };
        ent.xyz[2] = if (flags & 4) != 0 { ent.xyz[2] + z } else { z };
        self.carry(id);
        Ok(())
    }

    /// Reads `Entity.DATA_AIR_SUPPLY_ID` (index 1, serializer 1 = INT) when present on `self_id`.
    pub fn apply_set_entity_data(
        &self,
        self_id: i32,
        mut b: &[u8],
        air_supply: &mut i32,
        living_flags: &mut u8,
    ) -> Result<()> {
        let id = read_varint_i32(&mut b)?;
        if id != self_id {
            return Ok(());
        }
        while !b.is_empty() {
            let key = read_u8(&mut b)?;
            if key == 255 {
                break;
            }
            let ser = num(&mut b)?;
            match ser {
                0 => {
                    let v = read_u8(&mut b)?;
                    if key == 8 {
                        // LivingEntity flags: 0x01 using an item (eating)
                        *living_flags = v;
                    }
                }
                1 => {
                    let v = read_varint_i32(&mut b)?;
                    if key == 1 {
                        *air_supply = v;
                    }
                }
                2 => {
                    let _ = read_varlong_u64(&mut b)?;
                }
                3 => {
                    let _ = read_bytes(&mut b, 4)?;
                }
                _ => {
                    // Stop cleanly if an unrecognized metadata serializer appears later in the entry list.
                    break;
                }
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn nearest_item(&self, xyz: [f64; 3], max_dist: f64) -> Option<TrackedEntity> {
        let max_d2 = max_dist * max_dist;
        self.by_id
            .values()
            .filter(|e| e.is_item)
            .filter_map(|e| {
                let d2 = (e.xyz[0] - xyz[0]).powi(2)
                    + (e.xyz[1] - xyz[1]).powi(2)
                    + (e.xyz[2] - xyz[2]).powi(2);
                (d2 <= max_d2).then_some((d2, e))
            })
            .min_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(_, e)| e.clone())
    }

    /// A falling block (sand, gravel in the air) within `max_dist`.
    pub fn falling_block_near(&self, xyz: [f64; 3], max_dist: f64) -> bool {
        let max_d2 = max_dist * max_dist;
        self.by_id.values().any(|e| {
            e.name == "falling_block"
                && (e.xyz[0] - xyz[0]).powi(2)
                    + (e.xyz[1] - xyz[1]).powi(2)
                    + (e.xyz[2] - xyz[2]).powi(2)
                    <= max_d2
        })
    }

    pub fn hostiles_near(&self, xyz: [f64; 3], max_dist: f64) -> Vec<&TrackedEntity> {
        let near = |e: &TrackedEntity| {
            (0..3).map(|i| (e.xyz[i] - xyz[i]).powi(2)).sum::<f64>() <= max_dist * max_dist
        };
        self.by_id
            .values()
            .filter(|e| e.is_hostile && near(e))
            .collect()
    }

    pub fn nearest_hostile(&self, xyz: [f64; 3], max_dist: f64) -> Option<TrackedEntity> {
        let max_d2 = max_dist * max_dist;
        self.by_id
            .values()
            .filter(|e| e.is_hostile)
            .filter_map(|e| {
                let d2 = (e.xyz[0] - xyz[0]).powi(2)
                    + (e.xyz[1] - xyz[1]).powi(2)
                    + (e.xyz[2] - xyz[2]).powi(2);
                (d2 <= max_d2).then_some((d2, e))
            })
            .min_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(_, e)| e.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::var;

    #[test]
    fn a_rider_goes_where_its_mount_goes() {
        let mob = |id, name: &'static str| TrackedEntity {
            id,
            type_id: 0,
            name,
            is_item: false,
            is_hostile: true,
            xyz: [0.0, 1.0, 0.0],
        };
        let mut t = EntityTracker::default();
        t.by_id.insert(1, mob(1, "spider"));
        t.by_id.insert(2, mob(2, "skeleton"));
        t.apply_set_passengers(&[1, 1, 2]).unwrap();
        let mut mv = vec![1, 0]; // id, one plain step
        for d in [4096i16, 0, -4096] {
            mv.extend(d.to_be_bytes());
        }
        t.apply_move_entity(&mv).unwrap();
        assert_eq!(t.by_id[&2].xyz, [1.0, 1.5, -1.0]);
        // off again: it stays until the server moves it
        t.apply_set_passengers(&[1, 0]).unwrap();
        t.apply_move_entity(&mv).unwrap();
        assert_eq!(t.by_id[&2].xyz, [1.0, 1.5, -1.0]);
    }

    #[test]
    fn a_zombie_on_a_chicken_goes_where_the_chicken_goes() {
        let add = |id: usize, name: &str, x: f64| {
            let t = (0u32..300)
                .find(|&i| entity_info(i).is_some_and(|e| e.name == name))
                .unwrap();
            let mut b = var(id);
            b.extend([0u8; 16]);
            b.extend(var(t as usize));
            for v in [x, 1.0, 0.0] {
                b.extend(v.to_be_bytes());
            }
            b
        };
        let mut t = EntityTracker::default();
        t.apply_add_entity(&add(1, "chicken", 50.0)).unwrap();
        t.apply_add_entity(&add(2, "zombie", 50.0)).unwrap();
        t.apply_set_passengers(&[1, 1, 2]).unwrap();
        let mut mv = vec![1, 0]; // id, one plain step
        for d in [-4096i16, 0, 0] {
            mv.extend(d.to_be_bytes());
        }
        t.apply_move_entity(&mv).unwrap();
        assert_eq!(t.by_id[&2].xyz, [49.0, 1.5, 0.0]);
        assert!(!t.by_id[&1].is_hostile, "the chicken itself is left alone");
    }

    #[test]
    fn tracks_item_and_hostile_add_move_remove_and_air() {
        let item_type = (0u32..300)
            .find(|&id| entity_info(id).is_some_and(|e| e.name == "item"))
            .unwrap();
        let zombie_type = (0u32..300)
            .find(|&id| entity_info(id).is_some_and(|e| e.name == "zombie"))
            .unwrap();

        let mut tracker = EntityTracker::default();
        let mut add = Vec::new();
        add.extend(var(42));
        add.extend([0u8; 16]);
        add.extend(var(item_type as usize));
        add.extend(105.5f64.to_be_bytes());
        add.extend((-56.0f64).to_be_bytes());
        add.extend(97.5f64.to_be_bytes());
        tracker.apply_add_entity(&add).unwrap();

        let mut mv = Vec::new();
        mv.extend(var(42));
        mv.extend(var(0)); // onGround=false, stepCount=0 (Linear)
        mv.extend(2048i16.to_be_bytes()); // +0.5
        mv.extend(0i16.to_be_bytes());
        mv.extend((-4096i16).to_be_bytes()); // -1.0
        tracker.apply_move_entity(&mv).unwrap();

        let item = tracker.nearest_item([105.0, -56.0, 97.0], 10.0).unwrap();
        assert_eq!(item.id, 42);
        assert!((item.xyz[0] - 106.0).abs() < 1e-6);
        assert!((item.xyz[2] - 96.5).abs() < 1e-6);

        let mut add_z = Vec::new();
        add_z.extend(var(77));
        add_z.extend([1u8; 16]);
        add_z.extend(var(zombie_type as usize));
        add_z.extend(103.0f64.to_be_bytes());
        add_z.extend((-60.0f64).to_be_bytes());
        add_z.extend(100.0f64.to_be_bytes());
        tracker.apply_add_entity(&add_z).unwrap();
        assert_eq!(
            tracker
                .nearest_hostile([100.0, -60.0, 100.0], 16.0)
                .unwrap()
                .id,
            77
        );

        let mut air = 300;
        let mut meta = Vec::new();
        meta.extend(var(9)); // self id
        meta.push(1); // key 1 = DATA_AIR_SUPPLY_ID
        meta.extend(var(1)); // serializer INT
        meta.extend(var(120));
        meta.push(255);
        tracker
            .apply_set_entity_data(9, &meta, &mut air, &mut 0)
            .unwrap();
        assert_eq!(air, 120);

        let mut rm = Vec::new();
        rm.extend(var(1));
        rm.extend(var(42));
        tracker.apply_remove_entities(&rm).unwrap();
        assert!(tracker.nearest_item([105.0, -56.0, 97.0], 10.0).is_none());
    }
}
