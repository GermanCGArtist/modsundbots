use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use mub_core::{AppPaths, LauncherSettings, ProfileStore};
use mub_replay::{
    ReplaySession, ReplaySessionStatus, SpliceOptions, archive_raw_session, delete_raw_session,
    record_replay_export, recover_orphaned_recording, resolve_replay_target_dir,
    resolve_spliced_replay_path, scan_replay_workspace, send_replay_to_target, splice_session,
};

#[derive(Subcommand)]
pub enum ReplayAction {
    /// List discovered Flashback replay sessions and orphaned crashed recordings
    List,
    /// Inspect clips, gaps, bots, and spliced outputs for a session
    Inspect { session: String },
    /// Recover orphaned crashed Flashback temp recordings into raw clips
    Recover,
    /// Splice raw clips into a single deduplicated Flashback replay .zip per session.
    /// Several sessions (or --all-ready) are queued and spliced one after another,
    /// each one multithreaded.
    Splice {
        /// One or more session IDs, spliced in the order given
        #[arg(required_unless_present = "all_ready")]
        sessions: Vec<String>,
        /// Queue every session that is ready (not live) and not yet spliced
        #[arg(long)]
        all_ready: bool,
        /// Worker threads per splice (default: one per CPU core)
        #[arg(long, default_value_t = 0)]
        threads: usize,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        output: Option<PathBuf>,
        #[arg(long)]
        send_to: Option<String>,
        #[arg(long)]
        no_markers: bool,
        #[arg(long)]
        no_dedup: bool,
        #[arg(long, value_delimiter = ',')]
        drop_clips: Vec<String>,
    },
    /// Send a spliced replay .zip to a MUB profile, Modrinth profile, or folder path
    Send {
        spliced: String,
        #[arg(long)]
        to: String,
    },
    /// Archive or delete raw clips for a session
    Cleanup {
        session: String,
        #[arg(long, group = "cleanup_mode", required = true)]
        archive: bool,
        #[arg(long, group = "cleanup_mode", required = true)]
        delete: bool,
    },
}

pub fn handle_replay(
    action: ReplayAction,
    paths: &AppPaths,
    settings: &LauncherSettings,
) -> Result<()> {
    let prof_store = ProfileStore::load(&paths.profiles_file())?;
    match action {
        ReplayAction::List => {
            let scan = scan_replay_workspace(paths, &prof_store.profiles)?;
            if scan.sessions.is_empty() && scan.orphaned_temps.is_empty() {
                println!("No Flashback replay sessions or orphaned recordings found.");
                return Ok(());
            }
            for s in &scan.sessions {
                let dur_sec = s.total_duration_ms / 1000;
                let mb = s.total_raw_bytes as f64 / (1024.0 * 1024.0);
                println!(
                    "{} | status={} | project={} | clips={} | gaps={} | {}s | {:.2} MB | bots=[{}]",
                    s.session_id,
                    s.status,
                    s.project_name,
                    s.clips.len(),
                    s.gaps.len(),
                    dur_sec,
                    mb,
                    s.bots.join(", ")
                );
            }
            if !scan.orphaned_temps.is_empty() {
                println!(
                    "\nOrphaned crashed recordings ({}):",
                    scan.orphaned_temps.len()
                );
                for o in &scan.orphaned_temps {
                    println!(
                        "  {} | profile={} | ticks={} | chunks={}/{} | {} bytes",
                        o.temp_dir.display(),
                        o.profile_name.as_deref().unwrap_or(&o.profile_id),
                        o.total_ticks,
                        o.existing_chunk_count,
                        o.chunk_count,
                        o.size_bytes
                    );
                }
            }
        }
        ReplayAction::Inspect { session } => {
            let scan = scan_replay_workspace(paths, &prof_store.profiles)?;
            let s = scan
                .sessions
                .iter()
                .find(|s| s.session_id == session)
                .with_context(|| format!("Replay session '{session}' not found"))?;
            println!("Session:     {}", s.session_id);
            println!("Project:     {} (job={})", s.project_name, s.job_id);
            println!("Status:      {}", s.status);
            println!("MC / Dim:    {} / {}", s.mc_version, s.dimension);
            println!("Bots:        {}", s.bots.join(", "));
            println!(
                "Duration:    {} ms ({} ticks, {} bytes raw)",
                s.total_duration_ms, s.total_ticks, s.total_raw_bytes
            );
            println!("\nClips ({}):", s.clips.len());
            for c in &s.clips {
                println!(
                    "  {} | seq={} slot={} bot={} | {} ticks | {}->{} | {} bytes | {}",
                    c.clip_id,
                    c.sidecar.segment_seq,
                    c.sidecar.slot_id,
                    c.sidecar.bot_name,
                    c.sidecar.duration_ticks,
                    c.sidecar.start_reason,
                    c.sidecar.end_reason,
                    c.file_size_bytes,
                    c.zip_path.display()
                );
            }
            if !s.gaps.is_empty() {
                println!("\nTimeline gaps ({}):", s.gaps.len());
                for g in &s.gaps {
                    println!(
                        "  after {} -> before {} ({} ms)",
                        g.after_clip_id, g.before_clip_id, g.duration_ms
                    );
                }
            }
            if !s.spliced_records.is_empty() {
                println!("\nSpliced outputs ({}):", s.spliced_records.len());
                for r in &s.spliced_records {
                    println!(
                        "  {} | {} | {} bytes | {}",
                        r.id,
                        r.name,
                        r.output_bytes,
                        r.output_path.display()
                    );
                }
            }
        }
        ReplayAction::Recover => {
            let scan = scan_replay_workspace(paths, &prof_store.profiles)?;
            if scan.orphaned_temps.is_empty() {
                println!("No orphaned crashed Flashback recordings found.");
                return Ok(());
            }
            for orphan in &scan.orphaned_temps {
                let clip = recover_orphaned_recording(paths, orphan)?;
                println!(
                    "Recovered '{}' -> {} ({} ticks, {} bytes)",
                    orphan.temp_dir.display(),
                    clip.zip_path.display(),
                    clip.sidecar.duration_ticks,
                    clip.file_size_bytes
                );
            }
        }
        ReplayAction::Splice {
            sessions,
            all_ready,
            threads,
            name,
            output,
            send_to,
            no_markers,
            no_dedup,
            drop_clips,
        } => {
            let scan = scan_replay_workspace(paths, &prof_store.profiles)?;
            let mut queue: Vec<&ReplaySession> = Vec::new();
            for id in &sessions {
                let s = scan
                    .sessions
                    .iter()
                    .find(|s| &s.session_id == id)
                    .with_context(|| format!("Replay session '{id}' not found"))?;
                if !queue.iter().any(|q| q.session_id == s.session_id) {
                    queue.push(s);
                }
            }
            if all_ready {
                for s in &scan.sessions {
                    if s.status == ReplaySessionStatus::Ready
                        && !s.clips.is_empty()
                        && !queue.iter().any(|q| q.session_id == s.session_id)
                    {
                        queue.push(s);
                    }
                }
            }
            if queue.is_empty() {
                println!("No replay sessions to splice.");
                return Ok(());
            }
            if queue.len() > 1 && (name.is_some() || output.is_some()) {
                bail!("--name and --output only work when splicing a single session");
            }

            let total = queue.len();
            let mut failures = 0usize;
            for (pos, s) in queue.into_iter().enumerate() {
                if total > 1 {
                    println!(
                        "== Queue {}/{}: session {} ==",
                        pos + 1,
                        total,
                        s.session_id
                    );
                }
                let output_name = name.clone().unwrap_or_else(|| {
                    if s.project_name.is_empty() {
                        s.session_id.clone()
                    } else {
                        s.project_name.clone()
                    }
                });
                let opts = SpliceOptions {
                    output_name,
                    deduplicate_chunks: !no_dedup,
                    insert_handoff_markers: !no_markers,
                    drop_clip_ids: drop_clips.clone(),
                    threads,
                };
                let res = splice_session(
                    paths,
                    s,
                    output.as_deref(),
                    &opts,
                    |p| println!("[{}] {:>3.0}% {}", p.phase, p.fraction * 100.0, p.message),
                    None,
                );
                let res = match res {
                    Ok((res, _rec)) => res,
                    Err(e) if total > 1 => {
                        eprintln!("Splice of session '{}' failed: {e}", s.session_id);
                        failures += 1;
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                };
                println!(
                    "Spliced {} clip(s) ({} chunks, {} ticks) -> {} ({} bytes; chunk packets {}/{} unique; {:.1}s on {} threads)",
                    res.clip_count,
                    res.chunk_count,
                    res.total_ticks,
                    res.output_path.display(),
                    res.output_bytes,
                    res.unique_chunk_packets,
                    res.total_chunk_packets,
                    res.elapsed_ms as f64 / 1000.0,
                    res.threads_used
                );
                if let Some(target_query) = &send_to {
                    let target_dir =
                        resolve_replay_target_dir(paths, &prof_store, settings, target_query);
                    let dest = send_replay_to_target(&res.output_path, &target_dir)?;
                    record_replay_export(paths, &res.output_path, &dest)?;
                    println!("Sent spliced replay to {}", dest.display());
                }
            }
            if failures > 0 {
                bail!("{failures} of {total} queued splice(s) failed");
            }
        }
        ReplayAction::Send { spliced, to } => {
            let src = resolve_spliced_replay_path(paths, &spliced)?;
            let target_dir = resolve_replay_target_dir(paths, &prof_store, settings, &to);
            let dest = send_replay_to_target(&src, &target_dir)?;
            record_replay_export(paths, &src, &dest)?;
            println!("Sent '{}' -> '{}'", src.display(), dest.display());
        }
        ReplayAction::Cleanup {
            session,
            archive,
            delete,
        } => {
            let scan = scan_replay_workspace(paths, &prof_store.profiles)?;
            let s = scan
                .sessions
                .iter()
                .find(|s| s.session_id == session)
                .with_context(|| format!("Replay session '{session}' not found"))?;
            if archive {
                let dest = archive_raw_session(paths, s)?;
                println!(
                    "Archived raw clips for '{}' to {}",
                    s.session_id,
                    dest.display()
                );
            } else if delete {
                let freed = delete_raw_session(s)?;
                println!(
                    "Deleted raw clips for '{}' (freed {} bytes)",
                    s.session_id, freed
                );
            }
        }
    }
    Ok(())
}
