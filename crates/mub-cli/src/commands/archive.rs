use std::path::PathBuf;

use anyhow::Result;
use clap::Subcommand;
use mub_core::{
    AppPaths, add_quick_map, backup_soho_snapshot, index_soho_repo_path, ingest_soho_to_map,
    init_local_soho_repo, list_installed_client_jars, list_quick_maps, list_soho_stats,
    open_url_in_browser, parse_day_spec, remove_quick_map, repair_soho_repo_path,
    restore_soho_snapshot, serve_map_web_blocking, sweep_map_thumbs, verify_soho_repo,
};

use crate::CliSohoMode;

#[derive(Subcommand)]
pub enum ArchiveAction {
    /// Initialize a new empty Soho repository
    Init { repo: PathBuf },
    /// Back up a world folder or .zip into a Soho repository
    Backup {
        repo: PathBuf,
        input: PathBuf,
        id: String,
        #[arg(long, value_enum, default_value_t = CliSohoMode::Zstd)]
        mode: CliSohoMode,
    },
    /// List snapshots in a Soho repository
    List { repo: PathBuf },
    /// Show repository snapshot count, generations, and total disk usage
    Stats { repo: PathBuf },
    /// Restore a snapshot to a new folder or .zip file
    Restore {
        repo: PathBuf,
        id: String,
        output: PathBuf,
    },
    /// Build per-generation lookup tables and the memory-mapped restore index
    Index { repo: PathBuf },
    /// Verify all manifests and packs in a Soho repository
    Verify { repo: PathBuf },
    /// Verify and repair single-pack or single-manifest corruption
    Repair { repo: PathBuf },
    /// Incrementally ingest Soho snapshots into a Claudius block store for map viewing
    MapIngest {
        repo: PathBuf,
        /// Destination Claudius block store directory (defaults to <repo>.claudius)
        #[arg(long)]
        store: Option<PathBuf>,
        /// Day numbers or ranges to ingest, e.g. 1,50,100-105
        #[arg(long)]
        days: Option<String>,
    },
    /// Pre-render single-layer overview thumbnails for a Claudius block store
    MapSweep {
        store: PathBuf,
        /// Path to a vanilla Minecraft client .jar for block colors
        #[arg(long)]
        jar: PathBuf,
        /// Optional resource pack .zip or folder overlays (repeatable)
        #[arg(long = "pack")]
        packs: Vec<PathBuf>,
        /// Day numbers or ranges to sweep, e.g. 1,50,100-105
        #[arg(long)]
        days: Option<String>,
    },
    /// Make a web map of one world folder or .zip in the Quick maps library
    MapAdd {
        source: PathBuf,
        /// Name of the map (defaults to the folder or file name)
        #[arg(long)]
        name: Option<String>,
        /// Serve the new map and open it in your default browser
        #[arg(long)]
        open: bool,
        /// Minecraft client .jar for block colors (defaults to the newest installed one)
        #[arg(long)]
        jar: Option<PathBuf>,
    },
    /// List the maps in the Quick maps library
    MapList,
    /// Delete a map from the Quick maps library
    MapRemove { name: String },
    /// Start the interactive Claudius web map viewer for a block store
    MapView {
        store: PathBuf,
        /// Path to a vanilla Minecraft client .jar for block colors
        #[arg(long)]
        jar: PathBuf,
        /// Optional resource pack .zip or folder overlays (repeatable)
        #[arg(long = "pack")]
        packs: Vec<PathBuf>,
        /// Port to bind on 127.0.0.1 (falls back to any free port if busy)
        #[arg(long, default_value_t = 8123)]
        port: u16,
        /// Maximum cached tile size on disk in GiB
        #[arg(long, default_value_t = 10)]
        cache_gb: u64,
        /// Open the web view URL in your default browser once ready
        #[arg(long)]
        open: bool,
    },
}

pub fn handle_archive(action: ArchiveAction) -> Result<()> {
    match action {
        ArchiveAction::Init { repo } => {
            init_local_soho_repo(&repo)?;
            println!("Initialized Soho repository at {}", repo.display());
        }
        ArchiveAction::Backup {
            repo,
            input,
            id,
            mode,
        } => {
            let report = backup_soho_snapshot(&repo, &input, id, mode.into(), None)?;
            println!(
                "Snapshot '{}' backed up: world={} B, new={} B, parity={} B, objects={}, reused={}, chunks={}, {:.2}s",
                report.id,
                report.world_bytes,
                report.new_bytes,
                report.parity_bytes,
                report.objects,
                report.reused_files,
                report.scanned_chunks,
                report.seconds
            );
        }
        ArchiveAction::List { repo } => {
            let stats = list_soho_stats(&repo)?;
            for s in &stats.snapshots {
                println!("{}  {} files  {} bytes", s.id, s.file_count, s.total_bytes);
            }
            println!(
                "{} snapshot(s), {} generation(s), {} total bytes",
                stats.snapshots.len(),
                stats.generation_count,
                stats.total_bytes
            );
        }
        ArchiveAction::Stats { repo } => {
            let stats = list_soho_stats(&repo)?;
            println!(
                "snapshots={} generations={} total_bytes={}",
                stats.snapshots.len(),
                stats.generation_count,
                stats.total_bytes
            );
        }
        ArchiveAction::Restore { repo, id, output } => {
            let zip_out = output
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
            restore_soho_snapshot(&repo, &id, &output, zip_out, None)?;
            println!("Restored '{}' to {}", id, output.display());
        }
        ArchiveAction::Index { repo } => {
            let report = index_soho_repo_path(&repo)?;
            println!(
                "Indexed {} generation(s) (mapped_index={})",
                report.generations, report.has_mapped_index
            );
        }
        ArchiveAction::Verify { repo } => {
            let report = verify_soho_repo(&repo)?;
            println!("Verified {} generation(s): OK", report.generations_checked);
        }
        ArchiveAction::Repair { repo } => {
            let report = repair_soho_repo_path(&repo)?;
            println!(
                "Checked {} generation(s), repaired {} generation(s)",
                report.generations_checked, report.repaired_generations
            );
        }
        ArchiveAction::MapAdd {
            source,
            name,
            open,
            jar,
        } => {
            let paths = AppPaths::default_root()?;
            let map = add_quick_map(&paths, &source, name.as_deref(), None)?;
            println!(
                "Created quick map '{}' in {}",
                map.name,
                map.store_dir.display()
            );
            if open {
                let jar = jar
                    .or_else(|| {
                        list_installed_client_jars(&paths)
                            .into_iter()
                            .next()
                            .map(|(_, path)| path)
                    })
                    .ok_or_else(|| {
                        anyhow::anyhow!("No Minecraft client .jar installed; pass --jar")
                    })?;
                serve_map_web_blocking(map.store_dir, &jar, &[], 8123, 10, |url| {
                    let _ = open_url_in_browser(url);
                })?;
            }
        }
        ArchiveAction::MapList => {
            for map in list_quick_maps(&AppPaths::default_root()?) {
                println!("{}\t{}", map.name, map.store_dir.display());
            }
        }
        ArchiveAction::MapRemove { name } => {
            remove_quick_map(&AppPaths::default_root()?, &name)?;
            println!("Deleted quick map '{name}'");
        }
        ArchiveAction::MapIngest { repo, store, days } => {
            let store_dir = store.unwrap_or_else(|| {
                let mut os = repo.as_os_str().to_os_string();
                os.push(".claudius");
                PathBuf::from(os)
            });
            let day_set = days.as_deref().map(parse_day_spec).transpose()?;
            let summary = ingest_soho_to_map(&repo, &store_dir, day_set, None, |r| {
                println!(
                    "day={} snapshot={} new_sections={} errors={} {:.2}s",
                    r.day, r.snapshot, r.new_sections, r.errors, r.seconds
                );
            })?;
            println!(
                "Ingested +{} day(s) into {} ({} total days, {} new sections)",
                summary.days_added,
                store_dir.display(),
                summary.total_days,
                summary.new_sections
            );
        }
        ArchiveAction::MapSweep {
            store,
            jar,
            packs,
            days,
        } => {
            let day_set = days.as_deref().map(parse_day_spec).transpose()?;
            let drawn =
                sweep_map_thumbs(&store, &jar, &packs, day_set, None, |done, total, msg| {
                    println!("[{done}/{total}] {msg}");
                })?;
            println!("Pre-rendered {drawn} layer thumbnail slab(s)");
        }
        ArchiveAction::MapView {
            store,
            jar,
            packs,
            port,
            cache_gb,
            open,
        } => {
            serve_map_web_blocking(store, &jar, &packs, port, cache_gb, |url| {
                if open {
                    let _ = open_url_in_browser(url);
                }
            })?;
        }
    }
    Ok(())
}
