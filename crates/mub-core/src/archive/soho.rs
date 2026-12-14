use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::mpsc;

use crate::error::{MubError, Result};

use super::scanner::{compare_day_labels, sanitize_filename, sanitize_tag};
use super::staging::{move_or_copy_dir, unique_child_dir, unwrap_single_dir};
use super::{
    ArchiveEngine, ArchiveItemMode, ArchiveProgressEvent, ArchiveQueueItem, ArchiveRepoConfig,
    ArchiveSnapshot, ImportedRepoInfo, RebuildTarget, RepoSource, SohoBackupMode, SohoBackupReport,
    SohoIndexReport, SohoRepoStats, SohoVerifyReport,
};

pub fn init_local_soho_repo(path: &Path) -> Result<()> {
    if soho::is_repo(path) {
        return Ok(());
    }
    soho::init(path).map_err(|e| MubError::Soho(format!("soho init failed: {e}")))?;
    Ok(())
}

/// Inspect a local Soho repository and return structured snapshot/size statistics.
pub fn list_soho_stats(path: &Path) -> Result<SohoRepoStats> {
    soho::list(path).map_err(|e| MubError::Soho(format!("soho list failed: {e}")))
}

/// Back up a local world folder or `.zip` into a Soho repository.
pub fn backup_soho_snapshot(
    repo: &Path,
    source: &Path,
    snapshot_id: impl Into<String>,
    mode: SohoBackupMode,
    cancel: Option<&AtomicBool>,
) -> Result<SohoBackupReport> {
    soho::backup_snapshot(
        repo,
        source,
        snapshot_id.into(),
        mode,
        cancel,
        &mut |_, _| {},
    )
    .map_err(|e| {
        let msg = format!("{e:#}");
        if msg.contains("cancelled") {
            MubError::ArchiveCancelled
        } else if msg.contains("duplicate snapshot") {
            MubError::ArchiveDuplicate(msg)
        } else {
            MubError::Soho(format!("soho backup failed: {msg}"))
        }
    })
}

/// Restore a Soho snapshot into a destination directory or `.zip` file.
pub fn restore_soho_snapshot(
    repo: &Path,
    snapshot_id: &str,
    dest: &Path,
    zip_out: bool,
    cancel: Option<&AtomicBool>,
) -> Result<()> {
    soho::restore_snapshot(repo, snapshot_id, dest, zip_out, cancel, &mut |_, _| {}).map_err(|e| {
        let msg = format!("{e:#}");
        if msg.contains("cancelled") {
            MubError::ArchiveCancelled
        } else {
            MubError::Soho(format!("soho restore failed: {msg}"))
        }
    })
}

/// Verify all manifests and packs in a local Soho repository.
pub fn verify_soho_repo(repo: &Path) -> Result<SohoVerifyReport> {
    soho::verify_repo(repo).map_err(|e| MubError::Soho(format!("soho verify failed: {e}")))
}

/// Verify and repair single-pack or single-manifest corruption (or missing SOHO marker) by path.
pub fn repair_soho_repo_path(repo: &Path) -> Result<SohoVerifyReport> {
    soho::repair_repo(repo).map_err(|e| MubError::Soho(format!("soho repair failed: {e}")))
}

/// Build or refresh the Soho restore index for a local repository path.
pub fn index_soho_repo_path(repo: &Path) -> Result<SohoIndexReport> {
    soho::index_repo(repo).map_err(|e| MubError::Soho(format!("soho index failed: {e}")))
}

/// Validate and inspect an existing local Soho repository.
pub fn import_existing_soho_repo(path: &Path) -> Result<ImportedRepoInfo> {
    if !soho::is_repo(path) {
        return Err(MubError::Soho(format!(
            "No Soho repository marker (SOHO) found at {}",
            path.display()
        )));
    }
    let stats = list_soho_stats(path)?;
    let snapshots = soho_stats_to_snapshots(&stats);
    let fallback_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty() && *s != "soho_repo")
        .or_else(|| {
            path.parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
        })
        .unwrap_or("soho_world_archive")
        .to_string();
    let latest_snapshot_time = snapshots.last().map(|s| s.time.clone());
    Ok(ImportedRepoInfo {
        repo_target: path.to_string_lossy().to_string(),
        snapshot_count: snapshots.len(),
        suggested_name: fallback_name.clone(),
        suggested_project_tag: sanitize_tag(&fallback_name),
        latest_snapshot_time,
        snapshots,
    })
}

pub(crate) fn soho_stats_to_snapshots(stats: &SohoRepoStats) -> Vec<ArchiveSnapshot> {
    let mut snaps: Vec<ArchiveSnapshot> = stats
        .snapshots
        .iter()
        .map(|s| {
            let short_id: String = s.id.chars().take(16).collect();
            let mb = s.total_bytes as f64 / (1024.0 * 1024.0);
            let time = format!("{} files ({:.1} MiB)", s.file_count, mb);
            ArchiveSnapshot {
                id: s.id.clone(),
                short_id,
                time,
                day_tag: Some(s.id.clone()),
                project_tag: None,
                tags: vec![
                    format!("files:{}", s.file_count),
                    format!("bytes:{}", s.total_bytes),
                ],
                hostname: "soho".to_string(),
            }
        })
        .collect();
    snaps.sort_by(|a, b| compare_day_labels(a.display_label(), b.display_label()));
    snaps
}

/// Build per-generation lookup tables and the memory-mapped restore index for a Soho repository.
pub async fn index_soho_repo(cfg: &ArchiveRepoConfig) -> Result<SohoIndexReport> {
    if cfg.engine != ArchiveEngine::Soho {
        return Err(MubError::Soho(
            "Repository is not a Soho repository.".into(),
        ));
    }
    let local_repo = cfg
        .local_repo_path
        .clone()
        .ok_or_else(|| MubError::Soho("No local repository path configured.".into()))?;
    tokio::task::spawn_blocking(move || index_soho_repo_path(&local_repo))
        .await
        .map_err(|e| MubError::Soho(format!("Soho index task failed: {e}")))?
}

/// Verify and repair single-pack or single-manifest corruption in a Soho repository.
pub async fn repair_soho_repo(cfg: &ArchiveRepoConfig) -> Result<SohoVerifyReport> {
    if cfg.engine != ArchiveEngine::Soho {
        return Err(MubError::Soho(
            "Repository is not a Soho repository.".into(),
        ));
    }
    let local_repo = cfg
        .local_repo_path
        .clone()
        .ok_or_else(|| MubError::Soho("No local repository path configured.".into()))?;
    tokio::task::spawn_blocking(move || soho::repair_repo(&local_repo))
        .await
        .map_err(|e| MubError::Soho(format!("Soho repair task failed: {e}")))?
        .map_err(|e| MubError::Soho(format!("Soho repair failed: {e}")))
}

pub(crate) async fn run_soho_archive_queue(
    cfg: ArchiveRepoConfig,
    default_maps_dir: Option<PathBuf>,
    items: Vec<ArchiveQueueItem>,
    pause: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    progress_tx: mpsc::UnboundedSender<ArchiveProgressEvent>,
) {
    let selected: Vec<ArchiveQueueItem> = items.into_iter().filter(|i| i.selected).collect();
    let total = selected.len();
    if total == 0 {
        let _ = progress_tx.send(ArchiveProgressEvent::Completed {
            processed: 0,
            total_raw: 0,
            total_packed_added: 0,
            cancelled: false,
        });
        return;
    }

    let Some(local_repo) = cfg.local_repo_path.clone() else {
        let _ = progress_tx.send(ArchiveProgressEvent::Error(
            "Archiving requires a configured Local Repository path.".into(),
        ));
        return;
    };

    if let Err(e) = init_local_soho_repo(&local_repo) {
        let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
            "Failed to initialize Soho repository: {e}"
        )));
        return;
    }

    let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
        "Soho pipeline started: {total} item(s), mode={}, repo={}",
        cfg.soho_mode.as_str(),
        local_repo.display()
    )));

    let mut processed = 0usize;
    let mut total_raw = 0u64;
    let mut total_packed_added = 0u64;
    let mut was_cancelled = false;

    for (idx_zero, item) in selected.into_iter().enumerate() {
        let index = idx_zero + 1;
        if cancel.load(Ordering::Relaxed) {
            was_cancelled = true;
            break;
        }
        while pause.load(Ordering::Relaxed) {
            if cancel.load(Ordering::Relaxed) {
                was_cancelled = true;
                break;
            }
            let _ = progress_tx.send(ArchiveProgressEvent::Paused(true));
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        let _ = progress_tx.send(ArchiveProgressEvent::Paused(false));
        if was_cancelled || cancel.load(Ordering::Relaxed) {
            was_cancelled = true;
            break;
        }

        if item.mode == ArchiveItemMode::EmptySkip {
            let _ = progress_tx.send(ArchiveProgressEvent::ItemSkipped {
                index,
                total,
                label: item.label,
                reason: "empty directory".into(),
            });
            continue;
        }

        // Collect (snapshot_id, input_path) pairs for this item.
        // Soho reads .zip files and world folders directly without staging!
        let mut inputs: Vec<(String, PathBuf)> = Vec::new();
        let base_id = sanitize_filename(&item.label);
        if let Some(p) = &item.primary_zip {
            inputs.push((base_id.clone(), p.clone()));
            for sec in &item.secondary_world_zips {
                let stem = sec
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(sanitize_filename)
                    .unwrap_or_else(|| "extra".into());
                inputs.push((format!("{base_id}__{stem}"), sec.clone()));
            }
        } else if let Some(dir) = &item.fallback_world_dir {
            inputs.push((base_id.clone(), dir.clone()));
        } else {
            let _ = progress_tx.send(ArchiveProgressEvent::ItemSkipped {
                index,
                total,
                label: item.label,
                reason: "no world folder or .zip found for Soho".into(),
            });
            continue;
        }

        let _ = progress_tx.send(ArchiveProgressEvent::Stage {
            index,
            total,
            label: item.label.clone(),
            message: format!(
                "Soho backing up {} ({})...",
                item.label,
                cfg.soho_mode.as_str()
            ),
        });

        let mut item_raw = 0u64;
        let mut item_packed = 0u64;
        let mut item_secs = 0.0f64;
        let mut last_snap_id = String::new();
        let mut item_failed = false;

        let sub_total = inputs.len().max(1);
        for (sub_idx, (snap_id, src_path)) in inputs.into_iter().enumerate() {
            let repo_clone = local_repo.clone();
            let cancel_clone = Arc::clone(&cancel);
            let ptx = progress_tx.clone();
            let label_clone = item.label.clone();
            let mode = cfg.soho_mode;
            let snap_id_clone = snap_id.clone();

            let res = tokio::task::spawn_blocking(move || {
                let mut last_pct = -1.0f32;
                soho::backup_snapshot(
                    &repo_clone,
                    &src_path,
                    snap_id_clone,
                    mode,
                    Some(&cancel_clone),
                    &mut |done, count| {
                        let sub_frac = if count == 0 {
                            1.0
                        } else {
                            done as f32 / count as f32
                        };
                        let pct = ((sub_idx as f32 + sub_frac) / sub_total as f32).clamp(0.0, 1.0);
                        if (pct - last_pct).abs() >= 0.02 || done == count {
                            last_pct = pct;
                            let _ = ptx.send(ArchiveProgressEvent::ItemProgress {
                                label: label_clone.clone(),
                                phase: "SOHO".to_string(),
                                percent: pct,
                                detail: format!("{done}/{count} files"),
                            });
                        }
                    },
                )
            })
            .await;

            match res {
                Ok(Ok(report)) => {
                    item_raw = item_raw.saturating_add(report.world_bytes);
                    item_packed =
                        item_packed.saturating_add(report.new_bytes + report.parity_bytes);
                    item_secs += report.seconds;
                    last_snap_id = report.id.clone();
                    let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                        "[soho] {} -> {} new={}, parity={}, objects={}, reused={}, chunks={}, {:.2}s",
                        report.id,
                        item.label,
                        report.new_bytes,
                        report.parity_bytes,
                        report.objects,
                        report.reused_files,
                        report.scanned_chunks,
                        report.seconds
                    )));
                }
                Ok(Err(e)) => {
                    let msg = format!("{e:#}");
                    if msg.contains("cancelled") {
                        was_cancelled = true;
                    } else if msg.contains("duplicate snapshot") {
                        let _ = progress_tx.send(ArchiveProgressEvent::ItemSkipped {
                            index,
                            total,
                            label: item.label.clone(),
                            reason: format!("snapshot '{snap_id}' already exists"),
                        });
                    } else {
                        let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                            "Soho backup failed for {}: {msg}",
                            item.label
                        )));
                    }
                    item_failed = true;
                    break;
                }
                Err(e) => {
                    let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                        "Soho worker panicked for {}: {e}",
                        item.label
                    )));
                    item_failed = true;
                    break;
                }
            }
        }

        if was_cancelled {
            break;
        }
        if item_failed {
            continue;
        }

        processed += 1;
        total_raw = total_raw.saturating_add(item_raw);
        total_packed_added = total_packed_added.saturating_add(item_packed);

        let _ = progress_tx.send(ArchiveProgressEvent::ItemFinished {
            index,
            total,
            label: item.label,
            mode: item.mode,
            snapshot_id: last_snap_id,
            raw_bytes: item_raw,
            packed_added: item_packed,
            elapsed_secs: item_secs,
        });
    }

    if processed > 0 && cfg.soho_auto_index && !was_cancelled {
        let _ = progress_tx.send(ArchiveProgressEvent::Log(
            "Building Soho restore index...".into(),
        ));
        let repo_clone = local_repo.clone();
        match tokio::task::spawn_blocking(move || soho::index_repo(&repo_clone)).await {
            Ok(Ok(idx)) => {
                let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                    "Soho index ready ({} generation(s), mapped={}).",
                    idx.generations, idx.has_mapped_index
                )));
            }
            Ok(Err(e)) => {
                let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                    "Warning: Soho index failed: {e}"
                )));
            }
            Err(e) => {
                let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                    "Warning: Soho index task panicked: {e}"
                )));
            }
        }
    }

    if processed > 0
        && cfg.map_auto_ingest
        && !was_cancelled
        && let Some(store_dir) = cfg
            .map_store_path
            .as_ref()
            .filter(|p| !p.as_os_str().is_empty())
            .cloned()
            .or(default_maps_dir)
    {
        let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
            "Updating Claudius map store at {}...",
            store_dir.display()
        )));
        let repo_clone = local_repo.clone();
        let cancel_clone = Arc::clone(&cancel);
        let ptx = progress_tx.clone();
        match tokio::task::spawn_blocking(move || {
            super::map::ingest_soho_to_map(
                &repo_clone,
                &store_dir,
                None,
                Some(&cancel_clone),
                |r| {
                    let _ = ptx.send(ArchiveProgressEvent::Log(format!(
                        "[claudius] day={} ({}) +{} sections, {:.2}s",
                        r.day, r.snapshot, r.new_sections, r.seconds
                    )));
                },
            )
        })
        .await
        {
            Ok(Ok(summary)) => {
                let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                    "Claudius map updated: +{} day(s) ({} total in store).",
                    summary.days_added, summary.total_days
                )));
            }
            Ok(Err(e)) => {
                let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                    "Warning: Claudius map update failed: {e}"
                )));
            }
            Err(e) => {
                let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                    "Warning: Claudius map update panicked: {e}"
                )));
            }
        }
    }

    let _ = progress_tx.send(ArchiveProgressEvent::Completed {
        processed,
        total_raw,
        total_packed_added,
        cancelled: was_cancelled || cancel.load(Ordering::Relaxed),
    });
}

pub(crate) async fn rebuild_soho_snapshots(
    cfg: ArchiveRepoConfig,
    source: RepoSource,
    snapshots: Vec<ArchiveSnapshot>,
    target: RebuildTarget,
    progress_tx: mpsc::UnboundedSender<ArchiveProgressEvent>,
) {
    if source == RepoSource::GoogleDrive {
        let _ = progress_tx.send(ArchiveProgressEvent::Error(
            "Soho restore runs on the local repository. Switch Source to Local.".into(),
        ));
        return;
    }
    let Some(local_repo) = cfg.local_repo_path.clone() else {
        let _ = progress_tx.send(ArchiveProgressEvent::Error(
            "No local repository path configured.".into(),
        ));
        return;
    };

    let total = snapshots.len();
    let mut output_paths: Vec<PathBuf> = Vec::new();

    for (idx_zero, snap) in snapshots.into_iter().enumerate() {
        let index = idx_zero + 1;
        let label = sanitize_filename(snap.display_label());
        let _ = progress_tx.send(ArchiveProgressEvent::Stage {
            index,
            total,
            label: label.clone(),
            message: format!("Soho restoring {}...", snap.id),
        });

        let (dst, zip_out, is_instance_saves) = match &target {
            RebuildTarget::ExtractToFolder(dest_root) => {
                if let Err(e) = fs::create_dir_all(dest_root) {
                    let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                        "Failed to create {}: {e}",
                        dest_root.display()
                    )));
                    return;
                }
                (unique_child_dir(dest_root, &label), false, false)
            }
            RebuildTarget::ExportAsZip(dest_dir) => {
                if let Err(e) = fs::create_dir_all(dest_dir) {
                    let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                        "Failed to create {}: {e}",
                        dest_dir.display()
                    )));
                    return;
                }
                let mut zip_path = dest_dir.join(format!("{label}.zip"));
                if zip_path.exists() {
                    zip_path = dest_dir.join(format!("{label}_{}.zip", snap.short_id));
                }
                (zip_path, true, false)
            }
            RebuildTarget::IntoInstanceSaves {
                saves_dir,
                world_name_prefix,
            } => {
                if let Err(e) = fs::create_dir_all(saves_dir) {
                    let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                        "Failed to create {}: {e}",
                        saves_dir.display()
                    )));
                    return;
                }
                let prefix = sanitize_filename(world_name_prefix);
                let save_name = if prefix.is_empty() {
                    label.clone()
                } else {
                    format!("{prefix}_{label}")
                };
                (unique_child_dir(saves_dir, &save_name), false, true)
            }
        };

        let repo_clone = local_repo.clone();
        let snap_id = snap.id.clone();
        let dst_clone = dst.clone();
        let ptx = progress_tx.clone();
        let label_clone = label.clone();

        let res = tokio::task::spawn_blocking(move || {
            let mut last_pct = -1.0f32;
            soho::restore_snapshot(
                &repo_clone,
                &snap_id,
                &dst_clone,
                zip_out,
                None,
                &mut |done, count| {
                    let pct = if count == 0 {
                        1.0
                    } else {
                        (done as f32 / count as f32).clamp(0.0, 1.0)
                    };
                    if (pct - last_pct).abs() >= 0.02 || done == count {
                        last_pct = pct;
                        let _ = ptx.send(ArchiveProgressEvent::ItemProgress {
                            label: label_clone.clone(),
                            phase: "RESTORE".to_string(),
                            percent: pct,
                            detail: format!("{done}/{count} files"),
                        });
                    }
                },
            )
        })
        .await;

        match res {
            Ok(Ok(())) => {
                // If restoring into instance saves/ and the snapshot wrapped the world in a single folder,
                // unwrap one level so Minecraft sees saves/<name>/level.dat directly.
                if is_instance_saves && !dst.join("level.dat").is_file() {
                    let inner = unwrap_single_dir(&dst);
                    if inner != dst && inner.join("level.dat").is_file() {
                        let tmp = dst.with_extension("soho_unwrap_tmp");
                        if move_or_copy_dir(&inner, &tmp).is_ok() {
                            let _ = fs::remove_dir_all(&dst);
                            let _ = move_or_copy_dir(&tmp, &dst);
                        }
                    }
                }
                let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                    "[soho] Restored {} -> {}",
                    snap.id,
                    dst.display()
                )));
                output_paths.push(dst);
            }
            Ok(Err(e)) => {
                let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                    "Soho restore failed for {}: {e}",
                    snap.id
                )));
                return;
            }
            Err(e) => {
                let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                    "Soho restore task panicked: {e}"
                )));
                return;
            }
        }
    }

    let _ = progress_tx.send(ArchiveProgressEvent::RebuildFinished {
        rebuilt: output_paths.len(),
        output_paths,
    });
}
