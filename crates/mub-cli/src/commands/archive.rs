use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use mub_archive::{
    ArchiveProgressEvent, ArchiveRepoConfig, ArchiveRepoStore, HostKeyPolicy, MapView,
    SftpArchiveMode, SftpAuthKind, SftpClient, SftpCredentials, SftpKnownHostsStore,
    SftpProgressEvent, SftpServerStore, add_quick_map, backup_soho_snapshot,
    download_and_archive_from_sftp, download_remote_entries, export, find_ffmpeg,
    forget_damaged_map_days, index_soho_repo_path, ingest_soho_to_map, init_local_soho_repo,
    list_quick_maps, list_soho_stats, open_map_renderer, parse_day_spec, remove_quick_map,
    repair_soho_repo_path, resolve_client_jar, restore_soho_snapshot, serve_map_web_blocking,
    suggest_next_snapshot_label, sweep_map_thumbs, verify_soho_repo,
};
use mub_core::{AppPaths, list_installed_client_jars, open_url_in_browser};
use tokio::sync::mpsc;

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
        /// Read days with unreadable chunks again, e.g. of Minecraft 26.3 worlds
        #[arg(long)]
        retry_damaged: bool,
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
    /// Export an area of a map: timelapse video, image sequence and offline web view
    MapExport {
        /// Block store folder (a repository's map, or a quick map)
        store: PathBuf,
        /// Folder to write into
        #[arg(long)]
        out: PathBuf,
        /// Two corners in blocks, `x1,z1,x2,z2` (default: everything that changed)
        #[arg(long, allow_hyphen_values = true)]
        area: Option<String>,
        /// Long side of video and images: 4k, 8k, 16k or a number of pixels
        #[arg(long, default_value = "4k")]
        size: String,
        /// Fill 16:9 with the surrounding map instead of keeping the area's shape
        #[arg(long)]
        wide: bool,
        /// One colour per block instead of block textures
        #[arg(long)]
        colours: bool,
        /// Write a video (without --video, --images and --web: video and web view)
        #[arg(long)]
        video: bool,
        /// Write an image per day: jpg or png
        #[arg(long)]
        images: Option<String>,
        /// Write the offline web view
        #[arg(long)]
        web: bool,
        #[arg(long, default_value_t = 12)]
        fps: u32,
        #[arg(long, default_value_t = 0)]
        from: u32,
        #[arg(long, default_value_t = u32::MAX)]
        to: u32,
        /// Every nth day
        #[arg(long, default_value_t = 1)]
        step: u32,
        /// Keep days on which nothing changed
        #[arg(long)]
        all_days: bool,
        /// Keep old snapshots that were filed at a later day number
        #[arg(long)]
        out_of_order: bool,
        #[arg(long, default_value = "minecraft:overworld")]
        dim: String,
        #[arg(long, default_value_t = -64, allow_hyphen_values = true)]
        lo: i32,
        #[arg(long, default_value_t = 319, allow_hyphen_values = true)]
        hi: i32,
        /// Client .jar for the textures (defaults to the newest installed one)
        #[arg(long)]
        jar: Option<PathBuf>,
        #[arg(long = "pack")]
        packs: Vec<PathBuf>,
    },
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
    /// Browse, download, and archive worlds directly from an SFTP server
    Sftp {
        #[command(subcommand)]
        action: SftpAction,
    },
}

#[derive(Args)]
pub struct SftpConnArgs {
    /// Saved SFTP server name or ID (from sftp_servers.json)
    #[arg(long)]
    pub server: Option<String>,
    /// SFTP server hostname or IP (overrides --server)
    #[arg(long)]
    pub host: Option<String>,
    /// SFTP port (defaults to saved server port or 22)
    #[arg(long)]
    pub port: Option<u16>,
    /// SSH username (overrides --server)
    #[arg(long)]
    pub user: Option<String>,
    /// SSH password (overrides saved password)
    #[arg(long)]
    pub password: Option<String>,
    /// Path to SSH private key file
    #[arg(long)]
    pub key: Option<PathBuf>,
    /// Optional passphrase for encrypted SSH private key
    #[arg(long)]
    pub passphrase: Option<String>,
    /// Accept any SSH host key without checking sftp_known_hosts.json
    #[arg(long)]
    pub trust_host_key: bool,
}

#[derive(Subcommand)]
pub enum SftpAction {
    /// List files and directories on a remote SFTP server
    Ls {
        #[command(flatten)]
        conn: SftpConnArgs,
        /// Remote directory path
        #[arg(default_value = "/")]
        path: String,
    },
    /// Download files or folders from an SFTP server into a local directory
    Download {
        #[command(flatten)]
        conn: SftpConnArgs,
        /// Destination local directory
        #[arg(long)]
        out: PathBuf,
        /// Concurrent SFTP file downloads (1..=8)
        #[arg(long, default_value_t = 4)]
        concurrency: usize,
        /// Remote files or directories to download
        #[arg(required = true)]
        remote_paths: Vec<String>,
    },
    /// Download remote files/worlds into staging and back them up into a Soho repository
    Backup {
        #[command(flatten)]
        conn: SftpConnArgs,
        /// Local Soho repository directory
        #[arg(long)]
        repo: PathBuf,
        /// Snapshot ID (defaults to next Day_N or timestamp; omit for multi-zip auto-scan)
        #[arg(long)]
        id: Option<String>,
        /// Soho compression/chunk mode
        #[arg(long, value_enum, default_value_t = CliSohoMode::Zstd)]
        mode: CliSohoMode,
        /// Concurrent SFTP file downloads (1..=8)
        #[arg(long, default_value_t = 4)]
        concurrency: usize,
        /// Remote files or directories to download and archive
        #[arg(required = true)]
        remote_paths: Vec<String>,
    },
}

pub async fn handle_archive(action: ArchiveAction, paths: &AppPaths) -> Result<()> {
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
            if !stats.damaged.is_empty() {
                eprintln!(
                    "Warning: {} damaged snapshot(s) cannot be read: {}",
                    stats.damaged.len(),
                    stats.damaged.join(", ")
                );
            }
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
        ArchiveAction::MapIngest {
            repo,
            store,
            days,
            retry_damaged,
        } => {
            let store_dir = store.unwrap_or_else(|| {
                let mut os = repo.as_os_str().to_os_string();
                os.push(".claudius");
                PathBuf::from(os)
            });
            let day_set = days.as_deref().map(parse_day_spec).transpose()?;
            if retry_damaged {
                let gone = forget_damaged_map_days(&repo, &store_dir)?;
                println!("Reading {} damaged day(s) again: {gone:?}", gone.len());
            }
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
        ArchiveAction::MapExport {
            store,
            out,
            area,
            size,
            wide,
            colours,
            video,
            images,
            web,
            fps,
            from,
            to,
            step,
            all_days,
            out_of_order,
            dim,
            lo,
            hi,
            jar,
            packs,
        } => {
            let jar = resolve_client_jar(paths, jar.as_deref())
                .ok_or_else(|| anyhow::anyhow!("No client .jar installed; pass one with --jar"))?;
            let renderer = open_map_renderer(&store, &jar, &packs)?;
            let size = match size.to_ascii_lowercase().as_str() {
                "4k" => export::SIZES[0],
                "8k" => export::SIZES[1],
                "16k" => export::SIZES[2],
                other => other
                    .parse()
                    .map_err(|_| anyhow::anyhow!("--size is 4k, 8k, 16k or a number"))?,
            };
            let format = match images.as_deref() {
                None => None,
                Some("jpg" | "jpeg") => Some(export::ImageFormat::Jpeg),
                Some("png") => Some(export::ImageFormat::Png),
                Some(other) => bail!("--images is jpg or png, not {other}"),
            };
            let all = !video && !web && format.is_none();
            let video = if video || all {
                let encoder = export::codec(size).0;
                let ffmpeg = find_ffmpeg(&paths.tools_dir(), encoder).ok_or_else(|| {
                    anyhow::anyhow!("No ffmpeg with {encoder} found; install ffmpeg")
                })?;
                Some(export::VideoOptions { ffmpeg, fps })
            } else {
                None
            };
            let area = match area {
                Some(text) => {
                    let n = text
                        .split(',')
                        .map(|p| p.trim().parse::<i32>())
                        .collect::<Result<Vec<_>, _>>()
                        .ok()
                        .filter(|n| n.len() == 4)
                        .ok_or_else(|| anyhow::anyhow!("--area is x1,z1,x2,z2 in blocks"))?;
                    export::Area::new(n[0], n[1], n[2], n[3])
                }
                None => {
                    let last = renderer
                        .days()
                        .map_err(|e| anyhow::anyhow!("{e}"))?
                        .last()
                        .map(|d| d.day)
                        .ok_or_else(|| anyhow::anyhow!("The map is empty"))?;
                    let view = MapView {
                        day: last,
                        base: None,
                        dim: dim.clone(),
                        lo,
                        hi,
                        ghost: false,
                    };
                    export::changed_area(&renderer, &view)
                        .map_err(|e| anyhow::anyhow!("{e}"))?
                        .ok_or_else(|| anyhow::anyhow!("Nothing changed; pass --area"))?
                }
            };
            let job = export::ExportJob {
                area,
                size,
                framing: if wide {
                    export::Framing::Wide
                } else {
                    export::Framing::Shape
                },
                style: if colours {
                    export::Style::MapColours
                } else {
                    export::Style::Textured
                },
                dim,
                lo,
                hi,
                days: export::Days {
                    from,
                    to,
                    step,
                    skip_unchanged: !all_days,
                    out_of_order,
                },
                out,
                video,
                images: format,
                web: web || all,
            };
            let summary = export::export(&renderer, &job, &AtomicBool::new(false), |p| {
                println!("[{}/{}] {}", p.done, p.total, p.what);
            })
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "{} picture(s) of {}x{}, {} day(s) in the web view",
                summary.frames, summary.width, summary.height, summary.web_days
            );
            for path in summary.outputs {
                println!("{}", path.display());
            }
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
        ArchiveAction::Sftp { action } => handle_sftp(action, paths).await?,
    }
    Ok(())
}

async fn connect_sftp_from_args(conn: &SftpConnArgs, paths: &AppPaths) -> Result<Arc<SftpClient>> {
    let servers = SftpServerStore::load(&paths.sftp_servers_file())?;
    let saved = match conn.server.as_deref() {
        Some(q) => Some(
            servers
                .find_by_name_or_id(q)
                .ok_or_else(|| anyhow::anyhow!("Saved SFTP server '{q}' not found"))?
                .clone(),
        ),
        None => None,
    };

    let host = conn
        .host
        .clone()
        .or_else(|| saved.as_ref().map(|s| s.host.clone()))
        .ok_or_else(|| anyhow::anyhow!("Provide --server or --host"))?;
    let port = conn
        .port
        .or_else(|| saved.as_ref().map(|s| s.port))
        .unwrap_or(22);
    let user = conn
        .user
        .clone()
        .or_else(|| saved.as_ref().map(|s| s.username.clone()))
        .ok_or_else(|| anyhow::anyhow!("Provide --server or --user"))?;

    let creds = if let Some(ref key_path) = conn.key {
        SftpCredentials::KeyFile {
            path: key_path.clone(),
            passphrase: conn.passphrase.clone(),
        }
    } else if let Some(ref pw) = conn.password {
        SftpCredentials::Password(pw.clone())
    } else if let Some(ref srv) = saved {
        match srv.auth_kind {
            SftpAuthKind::Password => {
                let pw = srv.saved_password.clone().ok_or_else(|| {
                    anyhow::anyhow!(
                        "Server '{}' has no saved password; pass --password",
                        srv.name
                    )
                })?;
                SftpCredentials::Password(pw)
            }
            SftpAuthKind::KeyFile => {
                let key_path = srv.key_path.clone().ok_or_else(|| {
                    anyhow::anyhow!("Server '{}' has no key_path; pass --key", srv.name)
                })?;
                SftpCredentials::KeyFile {
                    path: key_path,
                    passphrase: conn.passphrase.clone(),
                }
            }
        }
    } else {
        bail!("Provide --password or --key (or a saved --server)");
    };

    let policy = if conn.trust_host_key {
        HostKeyPolicy::AcceptAny
    } else {
        let known = SftpKnownHostsStore::load(&paths.sftp_known_hosts_file())?;
        HostKeyPolicy::CheckKnownHosts(known)
    };

    let client = SftpClient::connect(host, port, user, creds, policy).await?;
    Ok(Arc::new(client))
}

async fn handle_sftp(action: SftpAction, paths: &AppPaths) -> Result<()> {
    match action {
        SftpAction::Ls { conn, path } => {
            let client = connect_sftp_from_args(&conn, paths).await?;
            let resolved = client.canonicalize(&path).await.unwrap_or(path);
            let entries = client.list_dir(&resolved).await?;
            println!("Listing {resolved} ({} entries):", entries.len());
            for e in entries {
                let kind = if e.is_dir {
                    "DIR "
                } else if e.is_symlink {
                    "LNK "
                } else {
                    "FILE"
                };
                println!("  [{kind}] {:>12}  {}", e.size, e.name);
            }
            let _ = client.disconnect().await;
        }
        SftpAction::Download {
            conn,
            out,
            concurrency,
            remote_paths,
        } => {
            let client = connect_sftp_from_args(&conn, paths).await?;
            let pause = Arc::new(AtomicBool::new(false));
            let cancel = Arc::new(AtomicBool::new(false));
            let (tx, mut rx) = mpsc::unbounded_channel();
            let printer = tokio::spawn(async move {
                while let Some(ev) = rx.recv().await {
                    match ev {
                        SftpProgressEvent::Log(m) => println!("{m}"),
                        SftpProgressEvent::Completed {
                            files_done,
                            bytes_done,
                            cancelled,
                            ..
                        } => {
                            println!(
                                "SFTP download finished: {files_done} file(s), {bytes_done} bytes (cancelled={cancelled})"
                            );
                        }
                        SftpProgressEvent::Error(e) => eprintln!("ERROR: {e}"),
                        _ => {}
                    }
                }
            });
            let res = download_remote_entries(
                client.clone(),
                remote_paths,
                out,
                concurrency,
                pause,
                cancel,
                tx,
            )
            .await;
            let _ = printer.await;
            let _ = client.disconnect().await;
            res?;
        }
        SftpAction::Backup {
            conn,
            repo,
            id,
            mode,
            concurrency,
            remote_paths,
        } => {
            let client = connect_sftp_from_args(&conn, paths).await?;
            init_local_soho_repo(&repo)?;
            let existing_tags: HashSet<String> = list_soho_stats(&repo)
                .map(|st| st.snapshots.into_iter().map(|s| s.id).collect())
                .unwrap_or_default();

            let archive_mode = match id {
                Some(label) => SftpArchiveMode::SingleSnapshot { label },
                None => {
                    let all_zips = remote_paths.len() > 1
                        && remote_paths
                            .iter()
                            .all(|p| p.to_ascii_lowercase().ends_with(".zip"));
                    if all_zips {
                        SftpArchiveMode::PerItemScan
                    } else {
                        SftpArchiveMode::SingleSnapshot {
                            label: suggest_next_snapshot_label(&existing_tags),
                        }
                    }
                }
            };

            let repo_name = repo
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("sftp_archive")
                .to_string();
            let mut cfg = ArchiveRepoConfig::new_soho(
                repo_name,
                "sftp_archive",
                Some(repo.clone()),
                mode.into(),
                None,
            );
            // This config is only for this run. Map into the saved repository with the same
            // path, if there is one; a map under a throwaway id could never be opened.
            match ArchiveRepoStore::load(&paths.archives_file())?
                .repos
                .into_iter()
                .find(|r| r.local_repo_path.as_deref() == Some(repo.as_path()))
            {
                Some(saved) => {
                    cfg.id = saved.id;
                    cfg.map_store_path = saved.map_store_path;
                    cfg.map_auto_ingest = saved.map_auto_ingest;
                }
                None => cfg.map_auto_ingest = false,
            }
            let pause = Arc::new(AtomicBool::new(false));
            let cancel = Arc::new(AtomicBool::new(false));
            let (tx, mut rx) = mpsc::unbounded_channel();
            let printer = tokio::spawn(async move {
                while let Some(ev) = rx.recv().await {
                    match ev {
                        ArchiveProgressEvent::Log(m) => println!("{m}"),
                        ArchiveProgressEvent::ItemFinished {
                            label,
                            snapshot_id,
                            raw_bytes,
                            packed_added,
                            elapsed_secs,
                            ..
                        } => {
                            println!(
                                "Archived '{label}' -> snap={snapshot_id} ({raw_bytes} B -> {packed_added} B in {elapsed_secs:.2}s)"
                            );
                        }
                        ArchiveProgressEvent::Completed {
                            processed,
                            cancelled,
                            ..
                        } => {
                            println!("Completed: {processed} snapshot(s), cancelled={cancelled}");
                        }
                        ArchiveProgressEvent::ItemFailed { label, error, .. } => {
                            eprintln!("FAILED '{label}': {error}");
                        }
                        ArchiveProgressEvent::Error(e) => eprintln!("ERROR: {e}"),
                        _ => {}
                    }
                }
            });

            download_and_archive_from_sftp(
                client.clone(),
                remote_paths,
                archive_mode,
                existing_tags,
                cfg,
                paths.tools_dir(),
                paths.archive_staging_dir(),
                concurrency,
                pause,
                cancel,
                tx,
            )
            .await;
            let _ = printer.await;
            let _ = client.disconnect().await;
        }
    }
    Ok(())
}
