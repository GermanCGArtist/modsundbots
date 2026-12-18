//! `sweep`: draw the layer thumbnails of whole days ahead of time.

use super::thumbs::{Slabs, Thumbs};
use super::tiles::Res;
use claudius_assets::BlockPalette;
use claudius_store::{Cache, SharedStore, StoreSource};
use claudius_world::ChunkSource;
use rayon::prelude::*;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

pub fn sweep(
    store: &Path,
    jar: &Path,
    packs: &[PathBuf],
    days: Option<HashSet<u32>>,
) -> Result<(), Box<dyn std::error::Error>> {
    sweep_with_progress(store, jar, packs, days, None, |done, total, msg| {
        println!("[{done}/{total}] {msg}");
    })
    .map(|_| ())
    .map_err(|e| -> Box<dyn std::error::Error> { e })
}

pub fn sweep_with_progress(
    store: &Path,
    jar: &Path,
    packs: &[PathBuf],
    days: Option<HashSet<u32>>,
    cancel: Option<&AtomicBool>,
    mut on_progress: impl FnMut(usize, usize, &str),
) -> Res<u32> {
    let pal = BlockPalette::from_jar_with_packs(jar, packs)?;
    let cache = Cache::open(&store.join("thumbs.db"))?;
    let thumbs = Thumbs {
        cache: &cache,
        pal: &pal,
    };
    let all_days: Vec<u32> = StoreSource::days(store)?
        .into_iter()
        .filter(|day| days.as_ref().is_none_or(|d| d.contains(day)))
        .collect();
    let shared = SharedStore::open(store)?;
    let total = all_days.len();
    let mut total_drawn = 0u32;
    for (idx, day) in all_days.into_iter().enumerate() {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            break;
        }
        let start = Instant::now();
        let src = StoreSource::open_shared(Arc::clone(&shared), day)?;
        for d in src.dimensions() {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                break;
            }
            // Block heights -64..319 in the overworld, 0..255 elsewhere, as section numbers.
            let (first, last) = if d.id == claudius_store::OVERWORLD {
                (-4, 19)
            } else {
                (0, 15)
            };
            let slabs = Slabs {
                src: &src,
                dim: &d.id,
                ghost: true,
            };
            let regions = src.regions(&d.id)?;
            let drawn = regions
                .par_iter()
                .map(|&r| {
                    thumbs
                        .fill(slabs, r, first, last)
                        .map_err(|e| format!("{}: {e}", r.file_name()))
                })
                .try_reduce(|| 0, |a, b| Ok(a + b))?;
            total_drawn += drawn;
            on_progress(
                idx + 1,
                total,
                &format!(
                    "day {day} {}: {} regions, {drawn} new slabs, {:.1} s",
                    d.id,
                    regions.len(),
                    start.elapsed().as_secs_f64()
                ),
            );
        }
    }
    Ok(total_drawn)
}
