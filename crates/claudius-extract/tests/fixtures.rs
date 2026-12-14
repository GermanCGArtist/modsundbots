//! Runs the extractor over every real fixture region (skipped when no fixtures exist).

use claudius_extract::{extract_region, Class, Classifier};
use claudius_world::{AnvilSource, ChunkSource};
use std::path::Path;

struct Basic;
impl Classifier for Basic {
    fn classify(&self, b: &str) -> Class {
        match b {
            "minecraft:air" | "minecraft:cave_air" | "minecraft:void_air" => Class::Skip,
            "minecraft:water" => Class::Liquid,
            _ => Class::Solid,
        }
    }
}

#[test]
fn extracts_every_fixture_region() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
    let Ok(dirs) = std::fs::read_dir(&root) else {
        return;
    };
    let mut regions = 0;
    for d in dirs.flatten().filter(|d| d.path().is_dir()) {
        let src = AnvilSource::open(d.path()).unwrap();
        for dim in src.dimensions().to_vec() {
            for r in src.regions(&dim.id).unwrap() {
                let g = extract_region(&src, &dim.id, r, &Basic).unwrap();
                assert_eq!(g.errors, 0, "{} {:?}", d.path().display(), r);
                assert!(g.chunks > 0);
                assert!(g.covered() > 0);
                regions += 1;
            }
        }
    }
    eprintln!("extracted {regions} fixture regions");
}
