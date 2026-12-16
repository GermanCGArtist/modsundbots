use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use eframe::egui;
use mub_core::{
    ExternalReplayTarget, MsaAuthClient, Profile, ProfileKind, SpliceOptions, SpliceResult,
    SplicedReplayRecord, archive_raw_session, build_instance_diagnostics, delete_raw_session,
    detect_modrinth_replay_targets, load_replay_index, open_in_file_manager, record_replay_export,
    recover_orphaned_recording, resolve_replay_target_dir, save_replay_index,
    scan_replay_workspace, send_replay_to_target, splice_session,
};

use crate::views::archive::ArchiveAction;
use crate::views::discover::ModsAction;
use crate::views::instance_detail::InstanceAction;
use crate::views::replays::{QueuedSplice, ReplaysAction};
use crate::views::wall::WallAction;

use super::{ActiveView, BgEvent, MubApp, ToastTone};

impl MubApp {
    pub fn launch_profiles(&mut self, profiles: Vec<Profile>) {
        self.launch_profiles_with_options(profiles, None, false);
    }

    pub fn launch_profiles_with_stagger(
        &mut self,
        profiles: Vec<Profile>,
        stagger_ms_override: Option<u64>,
    ) {
        self.launch_profiles_with_options(profiles, stagger_ms_override, false);
    }

    pub fn launch_profiles_with_options(
        &mut self,
        profiles: Vec<Profile>,
        stagger_ms_override: Option<u64>,
        force_refresh: bool,
    ) {
        let mut items = Vec::new();
        for p in profiles {
            let Some(acc_id) = &p.account_id else {
                self.push_toast(
                    ToastTone::Danger,
                    format!("Profile '{}' has no assigned account", p.name),
                );
                continue;
            };
            let Some(acc) = self.accounts.get(acc_id).cloned() else {
                self.push_toast(
                    ToastTone::Danger,
                    format!("Assigned account for '{}' not found", p.name),
                );
                continue;
            };
            items.push((p, acc));
        }

        if items.is_empty() {
            return;
        }

        let count = items.len();
        self.push_toast(
            ToastTone::Focus,
            format!("Preparing launch for {count} profile(s)..."),
        );

        let mgr = self.manager.clone();
        let paths = self.paths.clone();
        let settings = self.settings.clone();
        let tx = self.tx.clone();

        self.rt.spawn(async move {
            let mut refresh_set = tokio::task::JoinSet::new();
            for (idx, (p, acc)) in items.into_iter().enumerate() {
                let msa_client_id = settings.msa_client_id.clone();
                let tx_ref = tx.clone();
                refresh_set.spawn(async move {
                    if acc.is_msa()
                        && (force_refresh
                            || !acc.is_token_valid()
                            || (p.auto_restart
                                && acc.needs_proactive_refresh(chrono::Duration::hours(6))))
                    {
                        let client = MsaAuthClient::new(&msa_client_id);
                        match client.refresh_account(&acc).await {
                            Ok(refreshed) => {
                                let _ = tx_ref.send(BgEvent::AccountRefreshed(refreshed.clone()));
                                Some((idx, (p, refreshed)))
                            }
                            Err(e) => {
                                let _ = tx_ref.send(BgEvent::Toast(
                                    ToastTone::Danger,
                                    format!("Token refresh failed for {}: {e}", acc.username),
                                ));
                                None
                            }
                        }
                    } else {
                        Some((idx, (p, acc)))
                    }
                });
            }
            let mut indexed = Vec::new();
            while let Some(res) = refresh_set.join_next().await {
                if let Ok(Some(pair)) = res {
                    indexed.push(pair);
                }
            }
            indexed.sort_by_key(|(idx, _)| *idx);
            let prepared_items: Vec<_> = indexed.into_iter().map(|(_, item)| item).collect();
            let results = mgr
                .launch_batch_with_stagger(&paths, &settings, prepared_items, stagger_ms_override)
                .await;
            for (id, res) in results {
                if let Err(e) = res {
                    let _ = tx.send(BgEvent::Toast(
                        ToastTone::Danger,
                        format!("Launch failed ({id}): {e}"),
                    ));
                }
            }
        });
    }

    pub fn restart_issue_profiles(&mut self, ids: Vec<String>) {
        if ids.is_empty() {
            return;
        }
        let mut to_launch = Vec::new();
        let mut active_to_stop = Vec::new();
        for id in &ids {
            if let Some(p) = self.profiles.get(id).cloned() {
                if self.statuses.get(id).is_some_and(|s| s.state.is_active()) {
                    active_to_stop.push(id.clone());
                }
                to_launch.push(p);
            }
        }
        if to_launch.is_empty() {
            return;
        }

        if active_to_stop.is_empty() {
            self.launch_profiles_with_options(to_launch, None, true);
            return;
        }

        self.push_toast(
            ToastTone::Warn,
            format!("Restarting {} issue instance(s)...", to_launch.len()),
        );
        let mgr = self.manager.clone();
        let paths = self.paths.clone();
        let settings = self.settings.clone();
        let accounts = self.accounts.clone();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            for id in active_to_stop {
                let _ = mgr.stop_profile(&id).await;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            let mut prepared = Vec::new();
            for p in to_launch {
                let Some(acc_id) = &p.account_id else {
                    continue;
                };
                let Some(acc) = accounts.get(acc_id).cloned() else {
                    continue;
                };
                let acc = if acc.is_msa() {
                    let client = MsaAuthClient::new(&settings.msa_client_id);
                    match client.refresh_account(&acc).await {
                        Ok(r) => {
                            let _ = tx.send(BgEvent::AccountRefreshed(r.clone()));
                            r
                        }
                        Err(e) => {
                            let _ = tx.send(BgEvent::Toast(
                                ToastTone::Danger,
                                format!("Token refresh failed for {}: {e}", acc.username),
                            ));
                            continue;
                        }
                    }
                } else {
                    acc
                };
                prepared.push((p, acc));
            }
            let results = mgr
                .launch_batch_with_stagger(&paths, &settings, prepared, None)
                .await;
            for (id, res) in results {
                if let Err(e) = res {
                    let _ = tx.send(BgEvent::Toast(
                        ToastTone::Danger,
                        format!("Restart failed ({id}): {e}"),
                    ));
                }
            }
        });
    }

    pub fn copy_profile_diagnostics(&mut self, ctx: &egui::Context, profile_id: &str) {
        let Some(profile) = self.profiles.get(profile_id) else {
            self.push_toast(ToastTone::Warn, format!("Profile '{profile_id}' not found"));
            return;
        };
        let status = self.statuses.get(profile_id);
        let acc_name = profile
            .account_id
            .as_deref()
            .and_then(|aid| self.accounts.get(aid))
            .map(|a| a.username.as_str());
        let bundle = build_instance_diagnostics(&self.paths, profile, status, acc_name);
        ctx.copy_text(bundle);
        self.push_toast(
            ToastTone::Focus,
            format!("Copied diagnostics bundle for '{}'", profile.name),
        );
    }

    pub fn launch_collection(&mut self, collection_id: &str) {
        let Some(col) = self.collections.get(collection_id).cloned() else {
            return;
        };
        let to_launch: Vec<Profile> = col
            .profile_ids
            .iter()
            .filter_map(|pid| self.profiles.get(pid))
            .filter(|p| {
                !self
                    .statuses
                    .get(&p.id)
                    .is_some_and(|s| s.state.is_active())
            })
            .cloned()
            .collect();

        if to_launch.is_empty() {
            self.push_toast(
                ToastTone::Bot,
                format!("No idle bot instances in '{}' to start.", col.name),
            );
            return;
        }

        if let Some(c) = self.collections.get_mut(collection_id) {
            c.mark_started();
        }
        self.save_collections();

        self.push_toast(
            ToastTone::Bot,
            format!("Starting {} bot(s) in '{}'...", to_launch.len(), col.name),
        );
        self.launch_profiles_with_stagger(to_launch, col.stagger_ms);
    }

    pub fn stop_collection(&self, collection_id: &str) {
        let Some(col) = self.collections.get(collection_id) else {
            return;
        };
        let ids: Vec<String> = col
            .profile_ids
            .iter()
            .filter(|pid| self.statuses.get(*pid).is_some_and(|s| s.state.is_active()))
            .cloned()
            .collect();
        let mgr = self.manager.clone();
        let tx = self.tx.clone();
        let col_name = col.name.clone();
        let count = ids.len();
        self.rt.spawn(async move {
            for id in ids {
                let _ = mgr.stop_profile(&id).await;
            }
            if count > 0 {
                let _ = tx.send(BgEvent::Toast(
                    ToastTone::Danger,
                    format!("Stopped {count} active instance(s) in '{col_name}'"),
                ));
            }
        });
    }

    pub fn launch_all_bots(&mut self) {
        let bots: Vec<Profile> = self
            .profiles
            .profiles
            .iter()
            .filter(|p| {
                p.kind == ProfileKind::Bot
                    && !self
                        .statuses
                        .get(&p.id)
                        .is_some_and(|s| s.state.is_active())
            })
            .cloned()
            .collect();
        if bots.is_empty() {
            self.push_toast(ToastTone::Bot, "No idle bot profiles to launch.");
        } else {
            self.launch_profiles(bots);
        }
    }

    pub fn stop_profile(&self, profile_id: String) {
        let mgr = self.manager.clone();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            if let Err(e) = mgr.stop_profile(&profile_id).await {
                let _ = tx.send(BgEvent::Toast(
                    ToastTone::Danger,
                    format!("Failed to stop {profile_id}: {e}"),
                ));
            } else {
                let _ = tx.send(BgEvent::Toast(
                    ToastTone::Danger,
                    format!("Stopped instance {profile_id}"),
                ));
            }
        });
    }

    pub fn stop_all(&self) {
        self.manhattan_mgr.stop_all();
        let mgr = self.manager.clone();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let _ = mgr.stop_all().await;
            let _ = tx.send(BgEvent::Toast(
                ToastTone::Danger,
                "Sent stop signal to all active instances and Rust bots.".to_string(),
            ));
        });
    }

    pub fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        if dropped.is_empty() {
            return;
        }
        if self.active_view == ActiveView::Archives {
            let dropped_paths: Vec<PathBuf> = dropped.into_iter().filter_map(|f| f.path).collect();
            self.archive
                .enqueue_dropped_paths(&self.rt, ctx, dropped_paths);
            return;
        }
        for file in dropped {
            let Some(path) = file.path else {
                continue;
            };
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .unwrap_or_default();

            if ext == "mrpack" || ext == "zip" {
                self.spawn_import_pack(ctx, path, None, ProfileKind::Player);
            } else if ext == "jar" {
                let target_id = self
                    .target_profile_id
                    .clone()
                    .or_else(|| self.profiles.profiles.first().map(|p| p.id.clone()));
                let Some(pid) = target_id else {
                    self.push_toast(
                        ToastTone::Warn,
                        "Create a profile first before dropping .jar mod files.",
                    );
                    continue;
                };
                let Some(fname) = path.file_name() else {
                    continue;
                };
                let mods_dir = self.paths.mods_dir(&pid);
                if let Err(e) = std::fs::create_dir_all(&mods_dir) {
                    self.push_toast(ToastTone::Danger, format!("Failed to create mods/: {e}"));
                    continue;
                }
                let dest = mods_dir.join(fname);
                match std::fs::copy(&path, &dest) {
                    Ok(_) => {
                        self.mod_count_cache.remove(&pid);
                        self.instance_detail.content_dirty = true;
                        let pname = self
                            .profiles
                            .get(&pid)
                            .map(|p| p.name.as_str())
                            .unwrap_or(&pid);
                        self.push_toast(
                            ToastTone::Mr,
                            format!("Copied {} -> {}/mods/", fname.to_string_lossy(), pname),
                        );
                    }
                    Err(e) => {
                        self.push_toast(ToastTone::Danger, format!("Failed to copy .jar: {e}"));
                    }
                }
            } else {
                self.push_toast(
                    ToastTone::Warn,
                    format!(
                        "Unsupported dropped file '{}'. Drop .mrpack, .zip, or .jar.",
                        path.display()
                    ),
                );
            }
        }
    }

    pub fn handle_wall_actions(&mut self, actions: Vec<WallAction>, ctx: &egui::Context) {
        for action in actions {
            match action {
                WallAction::Show(id) => {
                    let mgr = self.manager.clone();
                    self.rt.spawn(async move {
                        mgr.set_window_hidden(&id, false, true).await;
                    });
                }
                WallAction::Hide(id) => {
                    let mgr = self.manager.clone();
                    self.rt.spawn(async move {
                        mgr.set_window_hidden(&id, true, false).await;
                    });
                }
                WallAction::HideAllBots | WallAction::ShowAll => {
                    let hide = matches!(action, WallAction::HideAllBots);
                    let ids: Vec<String> = self
                        .statuses
                        .values()
                        .filter(|s| matches!(s.state, mub_core::InstanceState::Running))
                        .filter(|s| {
                            !hide
                                || self
                                    .profiles
                                    .get(&s.profile_id)
                                    .map(|p| p.kind == ProfileKind::Bot)
                                    .unwrap_or(true)
                        })
                        .map(|s| s.profile_id.clone())
                        .collect();
                    let mgr = self.manager.clone();
                    self.rt.spawn(async move {
                        for id in ids {
                            mgr.set_window_hidden(&id, hide, false).await;
                        }
                    });
                }
                WallAction::UnhideOrphans => {
                    let tx = self.tx.clone();
                    self.rt.spawn(async move {
                        let n = tokio::task::spawn_blocking(mub_core::window::unhide_all_java)
                            .await
                            .unwrap_or(0);
                        let _ = tx.send(BgEvent::Toast(
                            ToastTone::Focus,
                            format!("Showed {n} hidden game window(s)"),
                        ));
                    });
                }
                WallAction::OpenConsole(id) => {
                    self.console_profile_id = Some(id);
                    self.active_view = ActiveView::Console;
                }
                WallAction::Stop(id) => {
                    self.stop_profile(id);
                }
                WallAction::Restart(id) => {
                    self.restart_issue_profiles(vec![id]);
                }
                WallAction::RestartIssues(ids) => {
                    self.restart_issue_profiles(ids);
                }
                WallAction::CopyDiagnostics(id) => {
                    self.copy_profile_diagnostics(ctx, &id);
                }
            }
        }
    }

    pub fn trigger_replay_scan(&mut self, ctx: &egui::Context) {
        self.replays.scanning = true;
        self.last_replay_scan = Instant::now();
        let paths = self.paths.clone();
        let profs = self.profiles.profiles.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let res = tokio::task::spawn_blocking(move || scan_replay_workspace(&paths, &profs))
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r.map_err(|e| e.to_string()));
            let _ = tx.send(BgEvent::ReplaysScanned(res));
            ctx.request_repaint();
        });
    }

    pub fn start_replay_splice(
        &mut self,
        ctx: &egui::Context,
        session: mub_core::ReplaySession,
        options: SpliceOptions,
        target_query: Option<String>,
    ) {
        let already = self
            .replays
            .splice_running
            .iter()
            .chain(self.replays.splice_queue.iter())
            .any(|j| j.session.session_id == session.session_id);
        if already {
            self.push_toast(
                ToastTone::Warn,
                format!(
                    "Session '{}' is already in the splice queue",
                    session.session_id
                ),
            );
            return;
        }
        let job = QueuedSplice {
            job_id: self.replays.next_splice_job_id,
            session,
            options,
            target_query,
        };
        self.replays.next_splice_job_id += 1;
        if self.replays.splicing {
            let name = job.options.output_name.clone();
            self.replays.splice_queue.push_back(job);
            self.push_toast(
                ToastTone::Focus,
                format!(
                    "Queued '{name}' (#{} in line)",
                    self.replays.splice_queue.len()
                ),
            );
            return;
        }
        self.run_splice_job(ctx, job);
    }

    pub fn start_next_queued_splice(&mut self, ctx: &egui::Context) {
        if self.replays.splicing {
            return;
        }
        if let Some(job) = self.replays.splice_queue.pop_front() {
            self.run_splice_job(ctx, job);
        }
    }

    fn run_splice_job(&mut self, ctx: &egui::Context, job: QueuedSplice) {
        let cancel = Arc::new(AtomicBool::new(false));
        self.replays.splicing = true;
        self.replays.splice_progress = None;
        self.replays.splice_cancel = Some(Arc::clone(&cancel));
        self.replays.splice_running = Some(job.clone());
        let QueuedSplice {
            session,
            options,
            target_query,
            ..
        } = job;

        let paths = self.paths.clone();
        let profiles = self.profiles.clone();
        let settings = self.settings.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();

        self.rt.spawn(async move {
            let tx_prog = tx.clone();
            let ctx_prog = ctx.clone();
            let res = tokio::task::spawn_blocking(
                move || -> std::result::Result<(SpliceResult, SplicedReplayRecord, Option<PathBuf>), String> {
                    let (sr, rec) = splice_session(
                        &paths,
                        &session,
                        None,
                        &options,
                        move |prog| {
                            let _ = tx_prog.send(BgEvent::ReplaySpliceProgress(prog));
                            ctx_prog.request_repaint();
                        },
                        Some(cancel.as_ref()),
                    )
                    .map_err(|e| e.to_string())?;

                    let sent_dest = if let Some(q) = target_query.as_deref().filter(|q| !q.is_empty()) {
                        let dir = resolve_replay_target_dir(&paths, &profiles, &settings, q);
                        let dest = send_replay_to_target(&sr.output_path, &dir)
                            .map_err(|e| e.to_string())?;
                        let _ = record_replay_export(&paths, &sr.output_path, &dest);
                        Some(dest)
                    } else {
                        None
                    };
                    Ok((sr, rec, sent_dest))
                },
            )
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);

            let _ = tx.send(BgEvent::ReplaySpliceFinished(res));
            ctx.request_repaint();
        });
    }

    pub fn handle_replays_actions(&mut self, actions: Vec<ReplaysAction>, ctx: &egui::Context) {
        for action in actions {
            match action {
                ReplaysAction::Rescan => self.trigger_replay_scan(ctx),
                ReplaysAction::ToggleAutoSplice => {
                    self.settings.replay_auto_splice = !self.settings.replay_auto_splice;
                    if let Err(e) = self.settings.save(&self.paths.settings_file()) {
                        self.push_toast(ToastTone::Danger, format!("Failed to save settings: {e}"));
                    } else {
                        self.refresh_settings_mtime();
                        self.push_toast(
                            ToastTone::Focus,
                            if self.settings.replay_auto_splice {
                                "Auto-splice on job completion: ON"
                            } else {
                                "Auto-splice on job completion: OFF"
                            },
                        );
                    }
                }
                ReplaysAction::SpliceSession {
                    mut session,
                    ordered_clip_ids,
                    options,
                    target_query,
                } => {
                    let mut by_id: HashMap<String, mub_core::ReplayClip> = session
                        .clips
                        .into_iter()
                        .map(|c| (c.clip_id.clone(), c))
                        .collect();
                    let mut reordered = Vec::with_capacity(by_id.len());
                    for id in ordered_clip_ids {
                        if let Some(c) = by_id.remove(&id) {
                            reordered.push(c);
                        }
                    }
                    reordered.extend(by_id.into_values());
                    session.clips = reordered;
                    self.start_replay_splice(ctx, session, options, target_query);
                }
                ReplaysAction::CancelSplice => {
                    self.push_toast(ToastTone::Warn, "Cancelling replay splice...");
                }
                ReplaysAction::RemoveQueuedSplice(job_id) => {
                    self.replays.splice_queue.retain(|j| j.job_id != job_id);
                }
                ReplaysAction::PrioritizeQueuedSplice(job_id) => {
                    if let Some(pos) = self
                        .replays
                        .splice_queue
                        .iter()
                        .position(|j| j.job_id == job_id)
                        && let Some(job) = self.replays.splice_queue.remove(pos)
                    {
                        self.replays.splice_queue.push_front(job);
                    }
                }
                ReplaysAction::ClearSpliceQueue => {
                    let n = self.replays.splice_queue.len();
                    self.replays.splice_queue.clear();
                    self.push_toast(ToastTone::Warn, format!("Cleared {n} queued splice(s)"));
                }
                ReplaysAction::RecoverOrphan(orphan) => {
                    let paths = self.paths.clone();
                    let tx = self.tx.clone();
                    let ctx = ctx.clone();
                    self.rt.spawn(async move {
                        let res = tokio::task::spawn_blocking(move || {
                            let clip = recover_orphaned_recording(&paths, &orphan)
                                .map_err(|e| e.to_string())?;
                            Ok(format!(
                                "Recovered crashed recording -> {}",
                                clip.zip_path
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("clip.zip")
                            ))
                        })
                        .await
                        .map_err(|e| e.to_string())
                        .and_then(|r| r);
                        let _ = tx.send(BgEvent::ReplayRecovered(res));
                        ctx.request_repaint();
                    });
                }
                ReplaysAction::DiscardOrphan(orphan) => {
                    if let Some(ip) = &orphan.in_progress_path {
                        let _ = std::fs::remove_file(ip);
                    }
                    match std::fs::remove_dir_all(&orphan.temp_dir) {
                        Ok(()) => {
                            self.push_toast(ToastTone::Warn, "Discarded orphaned temp recording");
                            self.trigger_replay_scan(ctx);
                        }
                        Err(e) => {
                            self.push_toast(
                                ToastTone::Danger,
                                format!("Failed to discard temp dir: {e}"),
                            );
                        }
                    }
                }
                ReplaysAction::SendSpliced {
                    spliced_path,
                    target_query,
                } => {
                    let dir = resolve_replay_target_dir(
                        &self.paths,
                        &self.profiles,
                        &self.settings,
                        &target_query,
                    );
                    match send_replay_to_target(&spliced_path, &dir) {
                        Ok(dest) => {
                            let _ = record_replay_export(&self.paths, &spliced_path, &dest);
                            self.push_toast(
                                ToastTone::Mr,
                                format!("Sent replay -> {}", dest.display()),
                            );
                            self.trigger_replay_scan(ctx);
                        }
                        Err(e) => {
                            self.push_toast(
                                ToastTone::Danger,
                                format!("Failed to send replay: {e}"),
                            );
                        }
                    }
                }
                ReplaysAction::OpenPath(path) => {
                    if let Err(e) = open_in_file_manager(&path) {
                        self.push_toast(ToastTone::Danger, format!("Open folder failed: {e}"));
                    }
                }
                ReplaysAction::DeleteSpliced(rec) => {
                    if rec.output_path.exists()
                        && let Err(e) = std::fs::remove_file(&rec.output_path)
                    {
                        self.push_toast(ToastTone::Danger, format!("Delete failed: {e}"));
                        continue;
                    }
                    if let Ok(mut idx) = load_replay_index(&self.paths) {
                        idx.spliced.retain(|s| s.id != rec.id);
                        let _ = save_replay_index(&self.paths, &idx);
                    }
                    self.push_toast(
                        ToastTone::Warn,
                        format!("Deleted spliced replay '{}'", rec.name),
                    );
                    self.trigger_replay_scan(ctx);
                }
                ReplaysAction::ArchiveRaw(session) => {
                    match archive_raw_session(&self.paths, &session) {
                        Ok(dest) => {
                            self.push_toast(
                                ToastTone::Mr,
                                format!("Archived raw clips -> {}", dest.display()),
                            );
                            self.trigger_replay_scan(ctx);
                        }
                        Err(e) => {
                            self.push_toast(ToastTone::Danger, format!("Archive failed: {e}"));
                        }
                    }
                }
                ReplaysAction::DeleteRaw(session) => match delete_raw_session(&session) {
                    Ok(freed) => {
                        let mb = freed as f64 / (1024.0 * 1024.0);
                        self.push_toast(
                            ToastTone::Warn,
                            format!("Deleted raw clips ({mb:.1} MB freed)"),
                        );
                        self.trigger_replay_scan(ctx);
                    }
                    Err(e) => {
                        self.push_toast(ToastTone::Danger, format!("Delete raw failed: {e}"));
                    }
                },
                ReplaysAction::DetectModrinthTargets => {
                    let found = detect_modrinth_replay_targets();
                    let mut added = 0usize;
                    for t in found {
                        if !self
                            .settings
                            .replay_external_targets
                            .iter()
                            .any(|e| e.path == t.path)
                        {
                            self.settings.replay_external_targets.push(t);
                            added += 1;
                        }
                    }
                    self.save_settings();
                    self.push_toast(
                        if added > 0 {
                            ToastTone::Mr
                        } else {
                            ToastTone::Focus
                        },
                        format!("Detected {added} new Modrinth Flashback profile(s)"),
                    );
                }
                ReplaysAction::AddExternalTarget { name, path } => {
                    let ts = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis())
                        .unwrap_or(0);
                    let slug: String = name
                        .chars()
                        .map(|c| {
                            if c.is_ascii_alphanumeric() {
                                c.to_ascii_lowercase()
                            } else {
                                '_'
                            }
                        })
                        .collect();
                    self.settings
                        .replay_external_targets
                        .push(ExternalReplayTarget {
                            id: format!("custom_{slug}_{ts}"),
                            name: name.clone(),
                            path,
                            source: "custom".to_string(),
                        });
                    self.save_settings();
                    self.push_toast(ToastTone::Mr, format!("Added replay target '{name}'"));
                }
                ReplaysAction::RemoveExternalTarget(id) => {
                    self.settings.replay_external_targets.retain(|t| t.id != id);
                    if self.replays.selected_target_key == id {
                        self.replays.selected_target_key.clear();
                    }
                    self.save_settings();
                    self.push_toast(ToastTone::Warn, "Removed external replay target");
                }
            }
        }
    }

    pub fn handle_archive_actions(&mut self, actions: Vec<ArchiveAction>) {
        for action in actions {
            match action {
                ArchiveAction::Toast(tone, msg) => {
                    self.push_toast(tone, msg);
                }
                ArchiveAction::TaskProgress(prog) => {
                    self.task_progress = prog;
                }
            }
        }
    }

    pub fn handle_instance_actions(&mut self, actions: Vec<InstanceAction>, ctx: &egui::Context) {
        for action in actions {
            match action {
                InstanceAction::Back => {
                    self.active_view = ActiveView::Instances;
                }
                InstanceAction::AddContent(pid) => {
                    self.target_profile_id = Some(pid.clone());
                    self.mods_view.lock_to_profile(pid);
                    self.active_view = ActiveView::Discover;
                }
                InstanceAction::Launch(p) => {
                    self.launch_profiles(vec![p]);
                }
                InstanceAction::Stop(pid) => {
                    self.stop_profile(pid);
                }
                InstanceAction::ProfileUpdated(updated) => {
                    self.mod_count_cache.remove(&updated.id);
                    self.profiles.upsert(updated);
                    self.save_profiles();
                }
                InstanceAction::ProfileCreated(created) => {
                    let cid = created.id.clone();
                    self.mod_count_cache.remove(&cid);
                    self.profiles.upsert(created);
                    self.save_profiles();
                    self.open_instance_detail(&cid);
                }
                InstanceAction::ProfileDeleted { id, delete_files } => {
                    self.profiles.remove(&id);
                    self.selected_profiles.remove(&id);
                    self.profile_update_counts.remove(&id);
                    self.mod_count_cache.remove(&id);
                    self.save_profiles();
                    if delete_files {
                        let dir = self.paths.instance_dir(&id);
                        if dir.exists() {
                            let _ = std::fs::remove_dir_all(&dir);
                        }
                    }
                    if self.target_profile_id.as_deref() == Some(&id) {
                        self.target_profile_id =
                            self.profiles.profiles.first().map(|p| p.id.clone());
                    }
                    self.active_view = ActiveView::Instances;
                    self.push_toast(
                        ToastTone::Danger,
                        if delete_files {
                            "Deleted profile and removed instance folder from disk."
                        } else {
                            "Deleted profile (instance files kept on disk)."
                        },
                    );
                }
                InstanceAction::UpdateCountChanged { profile_id, count } => {
                    self.mod_count_cache.remove(&profile_id);
                    self.profile_update_counts.insert(profile_id, count);
                }
                InstanceAction::CopyDiagnostics(id) => {
                    self.copy_profile_diagnostics(ctx, &id);
                }
                InstanceAction::Toast(tone, msg) => {
                    self.push_toast(tone, msg);
                }
                InstanceAction::TaskProgress(prog) => {
                    self.task_progress = prog;
                }
            }
        }
    }

    pub fn handle_mods_actions(&mut self, actions: Vec<ModsAction>) {
        for action in actions {
            match action {
                ModsAction::OpenConfig => {
                    self.active_view = ActiveView::Config;
                }
                ModsAction::ModpackCreated(profile) => {
                    let pid = profile.id.clone();
                    self.mod_count_cache.remove(&pid);
                    self.profiles.upsert(*profile);
                    self.save_profiles();
                    self.target_profile_id = Some(pid);
                }
                ModsAction::ToggleGitHubRepo { repo, enabled } => {
                    self.settings.set_github_repo_enabled(&repo, enabled);
                    self.save_settings();
                    self.push_toast(
                        ToastTone::Meta,
                        format!(
                            "{} GitHub project '{repo}'.",
                            if enabled { "Enabled" } else { "Disabled" }
                        ),
                    );
                }
                ModsAction::AddGitHubRepo(repo) => {
                    if self.settings.add_github_mod_repo(&repo) {
                        self.save_settings();
                        self.push_toast(ToastTone::Meta, format!("Added GitHub repo '{repo}'."));
                    } else {
                        self.settings.set_github_repo_enabled(&repo, true);
                        self.save_settings();
                        self.push_toast(
                            ToastTone::Focus,
                            format!("GitHub repo '{repo}' is already in your list (enabled)."),
                        );
                    }
                }
                ModsAction::Toast(tone, msg) => {
                    self.mod_count_cache.clear();
                    self.instance_detail.content_dirty = true;
                    self.push_toast(tone, msg);
                }
                ModsAction::TaskProgress(prog) => {
                    self.task_progress = prog;
                }
            }
        }
    }
}
