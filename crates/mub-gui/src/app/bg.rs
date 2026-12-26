use super::AppTask;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui;
use mub_core::{
    AccountRole, AccountStore, BotCollectionStore, CacheClearOptions, CacheKind, CatalogClient,
    ContentKind, CurseForgeClient, FleetUpdateOptions, InstanceState, LauncherSettings,
    MsaAuthClient, ProfileKind, ProfileStore, app_version, check_for_updates, clear_cache,
    download_and_install_update, format_bytes, import_curseforge_pack, import_mrpack,
    inspect_cache,
};
use mub_replay::{ReplaySessionStatus, SpliceOptions};

use crate::widgets::theme::{self, ThemePreset};

use super::{BgEvent, CfKeyStatus, MubApp, ToastTone, file_mtime};

impl MubApp {
    pub fn drain_events(&mut self, ctx: &egui::Context) {
        self.version_cache.drain();

        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                BgEvent::DeviceCodeReady(dev, role) => {
                    self.pending_device_code = Some((dev, role));
                }
                BgEvent::AccountAdded(acc) => {
                    self.pending_device_code = None;
                    let tone = if acc.role == AccountRole::Bot {
                        ToastTone::Bot
                    } else {
                        ToastTone::Player
                    };
                    self.push_toast(tone, format!("Signed in as {}", acc.username));
                    self.update_accounts(|s| s.upsert(acc.clone()));
                }
                BgEvent::AccountRefreshed(acc) => {
                    self.push_toast(
                        ToastTone::Mr,
                        format!("Refreshed token for {}", acc.username),
                    );
                    self.save_refreshed_account(acc);
                }
                BgEvent::StatusSnapshot(list) => {
                    self.statuses.clear();
                    let mut profiles_dirty = false;

                    for s in list {
                        match &s.state {
                            InstanceState::Running => {
                                if self.running_sessions.insert(s.profile_id.clone())
                                    && let Some(p) = self.profiles.get_mut(&s.profile_id)
                                {
                                    p.last_launched_at = Some(s.started_at);
                                    profiles_dirty = true;
                                }
                            }
                            InstanceState::Stopped { .. } | InstanceState::Failed { .. } => {
                                if self.running_sessions.remove(&s.profile_id)
                                    && let Some(p) = self.profiles.get_mut(&s.profile_id)
                                {
                                    let secs = s.elapsed_secs().max(0) as u64;
                                    p.playtime_secs = p.playtime_secs.saturating_add(secs);
                                    profiles_dirty = true;
                                }
                            }
                            InstanceState::Preparing | InstanceState::Restarting { .. } => {}
                        }
                        self.statuses.insert(s.profile_id.clone(), s);
                    }

                    if profiles_dirty {
                        self.save_profiles();
                    }
                }
                BgEvent::PackImported(res) => {
                    self.importing_pack = false;
                    self.tasks.remove(&AppTask::PackImport);
                    let pid = res.profile.id.clone();
                    let pname = res.profile.name.clone();
                    let restricted = res.restricted_files.len();
                    self.profiles.upsert(res.profile);
                    self.save_profiles();
                    self.mod_count_cache.remove(&pid);
                    self.target_profile_id = Some(pid);
                    self.show_import_pack = false;
                    self.import_pack_path.clear();
                    self.import_pack_name.clear();
                    self.push_toast(
                        if restricted > 0 {
                            ToastTone::Warn
                        } else {
                            ToastTone::Mr
                        },
                        format!(
                            "Imported pack '{pname}' ({} files, {} overrides{})",
                            res.downloaded_files,
                            res.extracted_overrides,
                            if restricted > 0 {
                                format!(", {restricted} restricted")
                            } else {
                                String::new()
                            }
                        ),
                    );
                }
                BgEvent::PackImportFailed(tone, msg) => {
                    self.importing_pack = false;
                    self.tasks.remove(&AppTask::PackImport);
                    self.push_toast(tone, msg);
                }
                BgEvent::ProfileUpdatesChecked(counts) => {
                    self.checking_all_updates = false;
                    self.tasks.remove(&AppTask::ProfileCheck);
                    let total: usize = counts.values().sum();
                    self.profile_update_counts = counts;
                    self.push_toast(
                        if total > 0 {
                            ToastTone::Warn
                        } else {
                            ToastTone::Mr
                        },
                        if total > 0 {
                            format!(
                                "Checked MR/CF/GH across profiles — {total} update(s) available"
                            )
                        } else {
                            "All profiles are up to date".to_string()
                        },
                    );
                }
                BgEvent::ProfileUpdatesFailed(err) => {
                    self.checking_all_updates = false;
                    self.tasks.remove(&AppTask::ProfileCheck);
                    self.push_toast(ToastTone::Danger, err);
                }
                BgEvent::FleetUpdateProgress {
                    current,
                    total,
                    stage,
                    detail,
                } => {
                    let frac = if total > 0 {
                        (current as f32 / total as f32).clamp(0.05, 0.99)
                    } else {
                        0.25
                    };
                    self.tasks
                        .insert(AppTask::FleetUpdate, (frac, format!("{stage}: {detail}")));
                }
                BgEvent::FleetUpdateFinished(res) => {
                    self.fleet_updating = false;
                    self.tasks.remove(&AppTask::FleetUpdate);
                    self.mod_count_cache.clear();
                    match res {
                        Ok(rep) => {
                            for d in &rep.details {
                                if !d.skipped_running && d.failed_mods.is_empty() {
                                    self.profile_update_counts.insert(d.profile_id.clone(), 0);
                                }
                            }
                            let skip_note = if rep.skipped_running.is_empty() {
                                String::new()
                            } else {
                                format!(", skipped {} running", rep.skipped_running.len())
                            };
                            self.push_toast(
                                if rep.total_mods_updated > 0 {
                                    ToastTone::Mr
                                } else {
                                    ToastTone::Focus
                                },
                                format!(
                                    "Fleet mods: {} updated across {} profile(s) ({} unique file(s){skip_note})",
                                    rep.total_mods_updated,
                                    rep.updated_profiles,
                                    rep.downloaded_unique_files,
                                ),
                            );
                        }
                        Err(e) => {
                            self.push_toast(
                                ToastTone::Danger,
                                format!("Fleet mod update failed: {e}"),
                            );
                        }
                    }
                }
                BgEvent::CfKeyTested(res) => match res {
                    Ok(true) => {
                        self.cf_key_status = CfKeyStatus::Valid;
                        self.mods_view.invalidate_catalog();
                        self.push_toast(
                            ToastTone::Cf,
                            "CurseForge API v1 key verified (Minecraft gameId=432 OK)",
                        );
                    }
                    Ok(false) => {
                        self.cf_key_status = CfKeyStatus::Invalid;
                        self.push_toast(
                            ToastTone::Danger,
                            "CurseForge API key rejected (401/403 Unauthorized)",
                        );
                    }
                    Err(e) => {
                        self.cf_key_status = CfKeyStatus::Invalid;
                        self.push_toast(ToastTone::Danger, format!("CurseForge test failed: {e}"));
                    }
                },
                BgEvent::AppUpdateChecked { silent, res } => {
                    self.checking_app_update = false;
                    match res {
                        Ok(info) => {
                            self.app_update_error = None;
                            let avail = info.update_available;
                            let tag = info.tag_name.clone();
                            self.app_update_check = Some(info);
                            if avail {
                                self.push_toast(
                                    ToastTone::Warn,
                                    format!(
                                        "Update available: {tag}. Select Update next to Stop All."
                                    ),
                                );
                            } else if !silent {
                                self.push_toast(
                                    ToastTone::Focus,
                                    format!("ModsUndBots v{} is up to date.", app_version()),
                                );
                            }
                        }
                        Err(e) => {
                            self.app_update_error = Some(e.clone());
                            if !silent {
                                self.push_toast(
                                    ToastTone::Danger,
                                    format!("Update check failed: {e}"),
                                );
                            }
                        }
                    }
                }
                BgEvent::ManhattanViewerInstalled(res) => {
                    self.installing_manhattan_viewer = false;
                    self.manhattan_viewer_install_error = res.err();
                }
                BgEvent::AppUpdateInstalled(res) => {
                    self.installing_app_update = false;
                    self.tasks.remove(&AppTask::AppUpdate);
                    match res {
                        Ok(installed) => {
                            let ver = installed.new_version.clone();
                            self.app_update_installed = Some(installed);
                            self.app_update_error = None;
                            self.push_toast(
                                ToastTone::Focus,
                                format!("Updated to v{ver}. Select Restart next to Stop All."),
                            );
                        }
                        Err(e) => {
                            self.app_update_error = Some(e.clone());
                            self.push_toast(
                                ToastTone::Danger,
                                format!("Update install failed: {e}"),
                            );
                        }
                    }
                }
                BgEvent::JavasDetected(list) => {
                    self.detecting_javas = false;
                    self.detected_javas = list;
                }
                BgEvent::CacheScanned(report) => {
                    self.scanning_cache = false;
                    self.cache_report = Some(report);
                }
                BgEvent::CacheCleared(res) => {
                    self.clearing_cache = false;
                    self.confirm_clear_cache = false;
                    self.mod_count_cache.clear();
                    if res.cleared.contains(&CacheKind::ArchiveIndex) {
                        self.archive.clear_snapshot_cache_in_memory();
                    }
                    let freed = format_bytes(res.freed_bytes);
                    let mut parts =
                        vec![format!("Cleared {freed} ({} file(s))", res.removed_files)];
                    if !res.skipped.is_empty() {
                        let skipped_list: Vec<_> = res
                            .skipped
                            .iter()
                            .map(|(k, why)| format!("{} ({why})", k.label()))
                            .collect();
                        parts.push(format!("skipped {}", skipped_list.join(", ")));
                    }
                    let tone = if !res.errors.is_empty() {
                        parts.push(format!(
                            "{} error(s): {}",
                            res.errors.len(),
                            res.errors[0].1
                        ));
                        ToastTone::Warn
                    } else if !res.skipped.is_empty() {
                        ToastTone::Warn
                    } else {
                        ToastTone::Focus
                    };
                    self.push_toast(tone, parts.join(" · "));
                    self.trigger_cache_scan(ctx);
                }
                BgEvent::ReplaysScanned(res) => {
                    self.replays.scanning = false;
                    match res {
                        Ok(scan) => {
                            self.replays
                                .apply_scan(scan, self.settings.replay_default_target.as_deref());
                            if self.settings.replay_auto_splice {
                                let ready_sessions: Vec<_> = self
                                    .replays
                                    .scan
                                    .sessions
                                    .iter()
                                    .filter(|s| {
                                        s.status == ReplaySessionStatus::Ready
                                            && !s.clips.is_empty()
                                            && !self.auto_spliced_sessions.contains(&s.session_id)
                                    })
                                    .cloned()
                                    .collect();
                                for sess in ready_sessions {
                                    self.auto_spliced_sessions.insert(sess.session_id.clone());
                                    let out_name = if sess.project_name.is_empty() {
                                        sess.session_id.clone()
                                    } else {
                                        format!(
                                            "{}_{}",
                                            sess.project_name.replace(' ', "_"),
                                            sess.session_id
                                        )
                                    };
                                    let opts = SpliceOptions {
                                        output_name: out_name,
                                        deduplicate_chunks: true,
                                        insert_handoff_markers: true,
                                        drop_clip_ids: Vec::new(),
                                        threads: 0,
                                    };
                                    self.start_replay_splice(
                                        ctx,
                                        sess,
                                        opts,
                                        self.settings.replay_default_target.clone(),
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            self.push_toast(ToastTone::Warn, format!("Replay scan failed: {e}"));
                        }
                    }
                }
                BgEvent::ReplaySpliceProgress(prog) => {
                    self.replays.splice_progress = Some(prog);
                }
                BgEvent::ReplaySpliceFinished(res) => {
                    self.replays.splicing = false;
                    self.replays.splice_progress = None;
                    self.replays.splice_cancel = None;
                    self.replays.splice_running = None;
                    let queue_note = if self.replays.splice_queue.is_empty() {
                        String::new()
                    } else {
                        format!(" · {} more queued", self.replays.splice_queue.len())
                    };
                    match res {
                        Ok((sr, _rec, sent_dest)) => {
                            let saved_note = if sr.total_chunk_packets > 0
                                && sr.unique_chunk_packets < sr.total_chunk_packets
                            {
                                let pct = ((sr.total_chunk_packets - sr.unique_chunk_packets)
                                    * 100)
                                    / sr.total_chunk_packets;
                                format!(" (-{pct}% chunk dedup)")
                            } else {
                                String::new()
                            };
                            let dest_note = sent_dest
                                .map(|p| format!(" -> {}", p.display()))
                                .unwrap_or_default();
                            self.push_toast(
                                ToastTone::Mr,
                                format!(
                                    "Spliced '{}' ({} clips{}) in {:.1}s on {} threads{dest_note}{queue_note}",
                                    sr.output_name,
                                    sr.clip_count,
                                    saved_note,
                                    sr.elapsed_ms as f64 / 1000.0,
                                    sr.threads_used
                                ),
                            );
                            self.trigger_replay_scan(ctx);
                        }
                        Err(e) => {
                            self.push_toast(
                                ToastTone::Danger,
                                format!("Splice failed: {e}{queue_note}"),
                            );
                        }
                    }
                    self.start_next_queued_splice(ctx);
                }
                BgEvent::ReplayRecovered(res) => match res {
                    Ok(msg) => {
                        self.push_toast(ToastTone::Mr, msg);
                        self.trigger_replay_scan(ctx);
                    }
                    Err(e) => {
                        self.push_toast(ToastTone::Danger, format!("Recovery failed: {e}"));
                    }
                },
                BgEvent::TaskProgress(prog) => {
                    if let Some(progress) = prog {
                        self.tasks.insert(AppTask::PackImport, progress);
                    } else {
                        self.tasks.remove(&AppTask::PackImport);
                    }
                }
                BgEvent::Toast(tone, msg) => {
                    self.push_toast(tone, msg);
                }
            }
        }
    }

    pub fn sync_external_stores_if_changed(&mut self, ctx: &egui::Context) {
        if self.last_store_check.elapsed() < Duration::from_secs(2) {
            return;
        }
        self.last_store_check = Instant::now();

        let acc_m = file_mtime(&self.paths.accounts_file());
        if acc_m != self.accounts_mtime || !self.can_save.accounts {
            self.accounts_mtime = acc_m;
            let loaded = AccountStore::load(&self.paths.accounts_file());
            let was_ok = std::mem::replace(&mut self.can_save.accounts, loaded.is_ok());
            if was_ok && let Err(e) = &loaded {
                self.report_load_error("accounts", e);
            }
            if let Ok(loaded) = loaded {
                self.accounts = loaded;
            }
        }
        let prof_m = file_mtime(&self.paths.profiles_file());
        if prof_m != self.profiles_mtime || !self.can_save.profiles {
            self.profiles_mtime = prof_m;
            let loaded = ProfileStore::load(&self.paths.profiles_file());
            let was_ok = std::mem::replace(&mut self.can_save.profiles, loaded.is_ok());
            if was_ok && let Err(e) = &loaded {
                self.report_load_error("profiles", e);
            }
            if let Ok(loaded) = loaded {
                self.profiles = loaded;
                self.mod_count_cache.clear();
            }
        }
        let col_m = file_mtime(&self.paths.collections_file());
        if col_m != self.collections_mtime || !self.can_save.collections {
            self.collections_mtime = col_m;
            let loaded = BotCollectionStore::load(&self.paths.collections_file());
            let was_ok = std::mem::replace(&mut self.can_save.collections, loaded.is_ok());
            if was_ok && let Err(e) = &loaded {
                self.report_load_error("collections", e);
            }
            if let Ok(loaded) = loaded {
                self.collections = loaded;
            }
        }
        let set_m = file_mtime(&self.paths.settings_file());
        if set_m != self.settings_mtime || !self.can_save.settings {
            self.settings_mtime = set_m;
            let loaded = LauncherSettings::load(&self.paths.settings_file());
            let was_ok = std::mem::replace(&mut self.can_save.settings, loaded.is_ok());
            if was_ok && let Err(e) = &loaded {
                self.report_load_error("settings", e);
            }
            if let Ok(loaded) = loaded {
                let next_theme = ThemePreset::from_id(&loaded.theme_palette);
                self.theme_preset = next_theme;
                theme::apply_appearance(ctx, next_theme, &loaded);
                self.cf_key_status = if loaded.effective_curseforge_api_key().is_some() {
                    CfKeyStatus::Untested
                } else {
                    CfKeyStatus::Unset
                };
                self.settings = loaded;
                self.mods_view.invalidate_catalog();
            }
        }
    }

    fn report_load_error(&mut self, what: &str, error: &mub_core::MubError) {
        self.push_toast(
            ToastTone::Danger,
            format!(
                "The {what} file can no longer be read ({error}). Changes are not saved until it is fixed."
            ),
        );
    }

    pub fn spawn_check_all_updates(&mut self, ctx: &egui::Context) {
        if self.checking_all_updates {
            return;
        }
        self.checking_all_updates = true;
        self.tasks.insert(
            AppTask::ProfileCheck,
            (0.15, "Checking mod updates across profiles...".to_string()),
        );
        let catalog = CatalogClient::with_github(
            self.settings.effective_curseforge_api_key(),
            self.settings.effective_github_update_token(),
            self.settings.github_mod_repos.clone(),
        );
        let paths = self.paths.clone();
        let profiles = self.profiles.profiles.clone();
        let disabled = self.settings.github_disabled_repos.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();

        self.rt.spawn(async move {
            let mut map = HashMap::new();
            for p in &profiles {
                let mut count = 0usize;
                for kind in [
                    ContentKind::Mod,
                    ContentKind::ResourcePack,
                    ContentKind::Shader,
                    ContentKind::DataPack,
                ] {
                    match catalog
                        .check_updates_with_disabled_repos(
                            &paths,
                            &p.id,
                            kind,
                            &p.mc_version,
                            &p.mod_loader,
                            &disabled,
                        )
                        .await
                    {
                        Ok(list) => count += list.len(),
                        Err(e) => {
                            let _ = tx.send(BgEvent::ProfileUpdatesFailed(format!(
                                "Update check failed for {} ({}): {e}",
                                p.name,
                                kind.label()
                            )));
                            ctx.request_repaint();
                            return;
                        }
                    }
                }
                map.insert(p.id.clone(), count);
            }
            let _ = tx.send(BgEvent::ProfileUpdatesChecked(map));
            ctx.request_repaint();
        });
    }

    pub fn trigger_fleet_mod_update(&mut self, ctx: &egui::Context, target_ids: Vec<String>) {
        if self.fleet_updating {
            return;
        }
        self.fleet_updating = true;
        self.tasks.insert(
            AppTask::FleetUpdate,
            (
                0.05,
                format!("Scanning mods across {} profile(s)...", target_ids.len()),
            ),
        );

        let catalog = CatalogClient::with_github(
            self.settings.effective_curseforge_api_key(),
            self.settings.effective_github_update_token(),
            self.settings.github_mod_repos.clone(),
        );
        let paths = self.paths.clone();
        let profiles = self.profiles.profiles.clone();
        let running_ids: HashSet<String> = self
            .statuses
            .iter()
            .filter(|(_, s)| s.state.is_active())
            .map(|(id, _)| id.clone())
            .collect();
        let disabled = self.settings.github_disabled_repos.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();

        self.rt.spawn(async move {
            let opts = FleetUpdateOptions {
                target_profile_ids: target_ids,
                running_profile_ids: running_ids,
                kinds: vec![ContentKind::Mod],
                disabled_github_repos: disabled,
            };
            let tx_prog = tx.clone();
            let ctx_prog = ctx.clone();
            let mut last_emit = Instant::now()
                .checked_sub(Duration::from_millis(120))
                .unwrap_or_else(Instant::now);
            let res = catalog
                .auto_update_fleet(&paths, &profiles, &opts, |prog| {
                    if prog.current >= prog.total
                        || last_emit.elapsed() >= Duration::from_millis(80)
                    {
                        last_emit = Instant::now();
                        let _ = tx_prog.send(BgEvent::FleetUpdateProgress {
                            current: prog.current,
                            total: prog.total,
                            stage: prog.stage,
                            detail: prog.detail,
                        });
                        ctx_prog.request_repaint();
                    }
                })
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(BgEvent::FleetUpdateFinished(res));
            ctx.request_repaint();
        });
    }

    pub fn spawn_import_pack(
        &mut self,
        ctx: &egui::Context,
        pack_path: PathBuf,
        custom_name: Option<String>,
        kind: ProfileKind,
    ) {
        if !pack_path.is_file() {
            self.push_toast(
                ToastTone::Danger,
                format!("Pack file not found: {}", pack_path.display()),
            );
            return;
        }
        let ext = pack_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();

        let paths = self.paths.clone();
        let max_concurrent = self.settings.max_concurrent_downloads;
        let cf_key = self.settings.effective_curseforge_api_key();
        let tx = self.tx.clone();
        let ctx = ctx.clone();

        self.importing_pack = true;
        self.tasks.insert(
            AppTask::PackImport,
            (0.15, format!("Importing {}...", pack_path.display())),
        );

        self.rt.spawn(async move {
            let tx_prog = tx.clone();
            let ctx_prog = ctx.clone();
            let on_prog = move |msg: String| {
                let _ = tx_prog.send(BgEvent::TaskProgress(Some((0.55, msg))));
                ctx_prog.request_repaint();
            };

            let res = if ext == "mrpack" {
                import_mrpack(
                    &paths,
                    &pack_path,
                    custom_name.as_deref(),
                    kind,
                    max_concurrent,
                    on_prog,
                )
                .await
            } else if ext == "zip" {
                let Some(key) = cf_key else {
                    let _ = tx.send(BgEvent::PackImportFailed(
                        ToastTone::Warn,
                        "Importing CurseForge .zip packs requires a CurseForge API key in 09 CONFIG."
                            .to_string(),
                    ));
                    ctx.request_repaint();
                    return;
                };
                let cf = CurseForgeClient::new(key);
                import_curseforge_pack(
                    &paths,
                    &pack_path,
                    &cf,
                    custom_name.as_deref(),
                    kind,
                    max_concurrent,
                    on_prog,
                )
                .await
            } else {
                let _ = tx.send(BgEvent::PackImportFailed(
                    ToastTone::Danger,
                    "Unsupported pack format. Expected .mrpack or CurseForge .zip.".to_string(),
                ));
                ctx.request_repaint();
                return;
            };

            match res {
                Ok(imported) => {
                    let _ = tx.send(BgEvent::PackImported(imported));
                }
                Err(e) => {
                    let _ = tx.send(BgEvent::PackImportFailed(
                        ToastTone::Danger,
                        format!("Pack import failed: {e}"),
                    ));
                }
            }
            ctx.request_repaint();
        });
    }

    pub fn start_msa_login(&mut self, role: AccountRole) {
        let client_id = self.settings.msa_client_id.clone();
        let client = MsaAuthClient::new(client_id);
        if client.uses_live_flow() {
            self.pending_live_auth = Some(role);
            self.live_auth_code_input.clear();
            return;
        }
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            match client.request_device_code().await {
                Ok(dev) => {
                    let _ = tx.send(BgEvent::DeviceCodeReady(dev.clone(), role));
                    match client.poll_device_code(&dev, role).await {
                        Ok(acc) => {
                            let _ = tx.send(BgEvent::AccountAdded(acc));
                        }
                        Err(e) => {
                            let _ = tx.send(BgEvent::Toast(
                                ToastTone::Danger,
                                format!("MSA sign-in failed: {e}"),
                            ));
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(BgEvent::Toast(
                        ToastTone::Danger,
                        format!("Device code request failed: {e}"),
                    ));
                }
            }
        });
    }

    pub fn complete_live_login(&mut self, role: AccountRole) {
        let input = self.live_auth_code_input.trim().to_string();
        if input.is_empty() {
            return;
        }
        let client_id = self.settings.msa_client_id.clone();
        let tx = self.tx.clone();
        self.pending_live_auth = None;
        self.live_auth_code_input.clear();
        self.rt.spawn(async move {
            let client = MsaAuthClient::new(client_id);
            match client.exchange_live_code(&input, role).await {
                Ok(acc) => {
                    let _ = tx.send(BgEvent::AccountAdded(acc));
                }
                Err(e) => {
                    let _ = tx.send(BgEvent::Toast(
                        ToastTone::Danger,
                        format!("Microsoft sign-in failed: {e}"),
                    ));
                }
            }
        });
    }

    pub fn trigger_cache_scan(&mut self, ctx: &egui::Context) {
        if self.scanning_cache || self.clearing_cache {
            return;
        }
        self.scanning_cache = true;
        let paths = self.paths.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let report = tokio::task::spawn_blocking(move || inspect_cache(&paths))
                .await
                .unwrap_or_default();
            let _ = tx.send(BgEvent::CacheScanned(report));
            ctx.request_repaint();
        });
    }

    pub fn trigger_clear_cache(&mut self, ctx: &egui::Context) {
        if self.clearing_cache || self.scanning_cache {
            return;
        }
        let kinds: Vec<CacheKind> = CacheKind::ALL
            .into_iter()
            .filter(|k| self.cache_selected.contains(k))
            .collect();
        if kinds.is_empty() {
            return;
        }
        let skip_instance_natives = self.statuses.values().any(|s| s.state.is_active());
        let skip_archive_data = self.archive.job_running || self.archive.has_active_map_work();
        if !skip_archive_data {
            let clear_archive_maps = kinds.contains(&CacheKind::ArchiveMaps);
            let clear_quick_maps = kinds.contains(&CacheKind::QuickMaps);
            if clear_archive_maps || clear_quick_maps {
                self.archive
                    .release_map_cache_handles(clear_archive_maps, clear_quick_maps);
            }
        }
        self.clearing_cache = true;
        self.confirm_clear_cache = false;
        let paths = self.paths.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                clear_cache(
                    &paths,
                    &CacheClearOptions {
                        kinds,
                        skip_instance_natives,
                        skip_archive_data,
                    },
                )
            })
            .await
            .unwrap_or_default();
            let _ = tx.send(BgEvent::CacheCleared(res));
            ctx.request_repaint();
        });
    }

    pub fn trigger_app_update_check(&mut self, ctx: &egui::Context, silent: bool) {
        if self.checking_app_update || self.installing_app_update {
            return;
        }
        self.checking_app_update = true;
        self.app_update_error = None;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        let token = self.settings.effective_github_update_token();
        self.rt.spawn(async move {
            let res = check_for_updates(token.as_deref())
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(BgEvent::AppUpdateChecked { silent, res });
            ctx.request_repaint();
        });
    }

    pub fn trigger_manhattan_viewer_install(&mut self, ctx: &egui::Context) {
        if self.installing_manhattan_viewer || self.installing_app_update {
            return;
        }
        self.installing_manhattan_viewer = true;
        self.manhattan_viewer_install_error = None;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        let token = self.settings.effective_github_update_token();
        self.rt.spawn(async move {
            let result = mub_core::updater::install_manhattan_viewer(token.as_deref())
                .await
                .map_err(|error| error.to_string());
            let _ = tx.send(BgEvent::ManhattanViewerInstalled(result));
            ctx.request_repaint();
        });
    }

    pub fn trigger_app_update_install(&mut self, ctx: &egui::Context) {
        let Some(check) = self.app_update_check.clone() else {
            return;
        };
        if self.installing_app_update || self.installing_manhattan_viewer || !check.update_available
        {
            return;
        }
        self.installing_app_update = true;
        self.app_update_error = None;
        self.tasks.insert(
            AppTask::AppUpdate,
            (0.35, format!("Downloading {}...", check.tag_name)),
        );
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        let token = self.settings.effective_github_update_token();
        self.rt.spawn(async move {
            let res = download_and_install_update(&check, token.as_deref())
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(BgEvent::AppUpdateInstalled(res));
            ctx.request_repaint();
        });
    }
}
