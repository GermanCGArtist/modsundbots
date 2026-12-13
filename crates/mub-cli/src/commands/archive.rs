use std::path::PathBuf;

use anyhow::Result;
use clap::Subcommand;
use mub_core::{
    backup_soho_snapshot, index_soho_repo_path, init_local_soho_repo, list_soho_stats,
    repair_soho_repo_path, restore_soho_snapshot, verify_soho_repo,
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
    }
    Ok(())
}
