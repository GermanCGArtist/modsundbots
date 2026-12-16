//! Immutable phase-lock snapshot matching `dev.manhattan.jobs.Protection`.

use crate::work::{Box3, Lock, World};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Zone {
    pub id: String,
    pub dimension: String,
    pub footprint: Vec<Box3>,
}

impl Zone {
    pub fn new(
        id: impl Into<String>,
        dimension: impl Into<String>,
        footprint: Vec<Box3>,
    ) -> Result<Self> {
        let id = id.into();
        let dimension = dimension.into();
        ensure!(
            !id.trim().is_empty()
                && id.len() <= 128
                && !dimension.trim().is_empty()
                && !footprint.is_empty(),
            "Invalid lock"
        );
        Ok(Self {
            id,
            dimension,
            footprint,
        })
    }

    pub fn contains(&self, x: i32, z: i32) -> bool {
        self.footprint
            .iter()
            .any(|b| b.x <= x && x <= b.east && b.z <= z && z <= b.south)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Protection {
    pub revision: i64,
    #[serde(default)]
    pub zones: Vec<Zone>,
}

impl Protection {
    pub fn empty() -> Self {
        Self {
            revision: 0,
            zones: Vec::new(),
        }
    }

    pub fn locked(&self, dimension: &str, x: i32, z: i32) -> bool {
        self.zones
            .iter()
            .any(|zone| zone.dimension == dimension && zone.contains(x, z))
    }

    pub fn to_locks(&self, server: &str) -> Vec<Lock> {
        let mut out = Vec::new();
        for zone in &self.zones {
            if server.trim().is_empty() || zone.dimension.trim().is_empty() {
                continue;
            }
            let world = World {
                server: server.to_owned(),
                dimension: zone.dimension.clone(),
            };
            for &footprint in &zone.footprint {
                out.push(Lock {
                    world: world.clone(),
                    footprint,
                });
            }
        }
        out
    }

    pub fn update(&self, expected: i64, zone: Zone, lock: bool) -> Result<Self> {
        ensure!(
            self.revision == expected,
            "Refresh phase locks before editing."
        );
        let mut copy = self.zones.clone();
        let before = copy.len();
        copy.retain(|z| !(z.id == zone.id && z.dimension == zone.dimension));
        let exists = copy.len() != before;
        ensure!(lock != exists, "Lock already changed.");
        if lock {
            copy.push(zone);
        }
        let next_rev = self
            .revision
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("Revision overflow"))?;
        Ok(Self {
            revision: next_rev,
            zones: copy,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_roundtrip_and_update() {
        let z = Zone::new(
            "p1",
            "minecraft:overworld",
            vec![Box3::new(0, 64, 0, 15, 64, 15).unwrap()],
        )
        .unwrap();
        let p0 = Protection::empty();
        assert!(!p0.locked("minecraft:overworld", 5, 5));
        let p1 = p0.update(0, z.clone(), true).unwrap();
        assert_eq!(p1.revision, 1);
        assert!(p1.locked("minecraft:overworld", 5, 5));
        assert!(!p1.locked("minecraft:the_nether", 5, 5));
        assert!(p1.update(0, z.clone(), false).is_err());
        let p2 = p1.update(1, z, false).unwrap();
        assert_eq!(p2.revision, 2);
        assert!(!p2.locked("minecraft:overworld", 5, 5));

        let json = serde_json::to_string(&p1).unwrap();
        let decoded: Protection = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, p1);
    }
}
