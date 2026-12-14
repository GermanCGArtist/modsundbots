//! Parses every real chunk under `tests/fixtures/dv*` (made by `claudius extract-fixtures`).
//! Passes trivially when no fixtures have been generated yet.

use claudius_world::{AnvilSource, ChunkSource};
use std::path::PathBuf;

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures")
}

#[test]
fn every_fixture_chunk_parses() {
    let Ok(entries) = std::fs::read_dir(fixtures_dir()) else {
        eprintln!("no fixtures yet, run `claudius extract-fixtures`");
        return;
    };
    let mut checked = 0;
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(version) = name.strip_prefix("dv").and_then(|v| v.parse::<i32>().ok()) else {
            continue;
        };
        let src = AnvilSource::open(e.path()).unwrap();
        for dim in src.dimensions().to_vec() {
            for region in src.regions(&dim.id).unwrap() {
                let scan = src.scan_region(&dim.id, region).unwrap();
                assert_eq!(scan.errors, 0, "{name}: {:?}", scan.error_samples);
                assert_eq!(
                    scan.data_versions.keys().copied().collect::<Vec<_>>(),
                    vec![version],
                    "{name}: wrong DataVersion"
                );
                for i in 0..1024 {
                    let pos = region.chunk_at(i);
                    if let Some(col) = src.read_chunk(&dim.id, pos).unwrap() {
                        assert_eq!(col.data_version, version);
                        assert_eq!((col.x, col.z), (pos.x, pos.z), "{name}: chunk position");
                        if col.is_full() {
                            assert!(
                                !col.sections.is_empty(),
                                "{name}: full chunk without sections"
                            );
                        }
                        checked += 1;
                    }
                }
            }
        }
    }
    eprintln!("parsed {checked} fixture chunks");
}
