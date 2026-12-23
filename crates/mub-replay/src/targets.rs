use std::collections::HashSet;
use std::path::{Path, PathBuf};

use mub_base::error::{MubError, Result};
use mub_base::paths::AppPaths;
use mub_base::profile::{ExternalReplayTarget, LauncherSettings, ProfileStore};

use super::{
    INPROGRESS_SIDECAR_SUFFIX, InProgressSidecar, ReplaySession, ReplaySessionStatus,
    clip_preview_path, is_pid_alive, load_replay_index, save_replay_index,
};
pub fn send_replay_to_target(spliced_zip: &Path, target_dir: &Path) -> Result<PathBuf> {
    if !spliced_zip.is_file() {
        return Err(MubError::Replay(format!(
            "Spliced replay not found: {}",
            spliced_zip.display()
        )));
    }
    let file_name = spliced_zip
        .file_name()
        .ok_or_else(|| MubError::Replay("Spliced replay path has no filename".into()))?;
    std::fs::create_dir_all(target_dir)?;
    let dest = target_dir.join(file_name);

    if let (Ok(src_c), Ok(dst_c)) = (
        std::fs::canonicalize(spliced_zip),
        std::fs::canonicalize(&dest),
    ) && src_c == dst_c
    {
        return Ok(dest);
    }

    if dest.exists() {
        std::fs::remove_file(&dest)?;
    }

    if std::fs::hard_link(spliced_zip, &dest).is_err() {
        std::fs::copy(spliced_zip, &dest)?;
    }
    Ok(dest)
}

pub fn archive_raw_session(paths: &AppPaths, session: &ReplaySession) -> Result<PathBuf> {
    if session.status == ReplaySessionStatus::Live {
        return Err(MubError::Replay(format!(
            "Cannot archive live session '{}'",
            session.session_id
        )));
    }

    let archive_dir = paths
        .replays_archive_dir()
        .join(sanitize_name(&session.session_id));
    std::fs::create_dir_all(&archive_dir)?;

    for clip in &session.clips {
        let preview = clip_preview_path(&clip.zip_path);
        for src in [&clip.zip_path, &clip.sidecar_path, &preview] {
            if src.is_file()
                && let Some(fname) = src.file_name()
            {
                let dst = archive_dir.join(fname);
                if std::fs::rename(src, &dst).is_err() {
                    std::fs::copy(src, &dst)?;
                    std::fs::remove_file(src)?;
                }
            }
        }
    }

    for dir in &session.raw_dirs {
        let _ = std::fs::remove_dir(dir);
    }

    Ok(archive_dir)
}

pub fn delete_raw_session(session: &ReplaySession) -> Result<u64> {
    if session.status == ReplaySessionStatus::Live {
        return Err(MubError::Replay(format!(
            "Cannot delete raw clips for live session '{}'",
            session.session_id
        )));
    }

    let mut freed_bytes: u64 = 0;
    for clip in &session.clips {
        let preview = clip_preview_path(&clip.zip_path);
        for path in [&clip.zip_path, &clip.sidecar_path, &preview] {
            if path.is_file() {
                if let Ok(meta) = std::fs::metadata(path) {
                    freed_bytes += meta.len();
                }
                std::fs::remove_file(path)?;
            }
        }
    }

    for dir in &session.raw_dirs {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file()
                    && let Some(name) = p.file_name().and_then(|s| s.to_str())
                    && name.ends_with(INPROGRESS_SIDECAR_SUFFIX)
                    && let Ok(raw) = std::fs::read_to_string(&p)
                    && let Ok(ip) = serde_json::from_str::<InProgressSidecar>(&raw)
                    && ip.session_id == session.session_id
                    && !is_pid_alive(ip.pid)
                {
                    if let Ok(meta) = std::fs::metadata(&p) {
                        freed_bytes += meta.len();
                    }
                    let _ = std::fs::remove_file(&p);
                }
            }
        }
        let _ = std::fs::remove_dir(dir);
    }

    Ok(freed_bytes)
}

pub fn detect_modrinth_replay_targets() -> Vec<ExternalReplayTarget> {
    let mut candidate_roots: Vec<PathBuf> = Vec::new();

    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
            let base = PathBuf::from(appdata);
            candidate_roots.push(base.join("ModrinthApp").join("profiles"));
            candidate_roots.push(base.join("com.modrinth.theseus").join("profiles"));
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            let app_sup = PathBuf::from(home)
                .join("Library")
                .join("Application Support");
            candidate_roots.push(app_sup.join("ModrinthApp").join("profiles"));
            candidate_roots.push(app_sup.join("com.modrinth.theseus").join("profiles"));
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(data_home) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            candidate_roots.push(
                PathBuf::from(data_home)
                    .join("ModrinthApp")
                    .join("profiles"),
            );
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            let h = PathBuf::from(home);
            candidate_roots.push(
                h.join(".local")
                    .join("share")
                    .join("ModrinthApp")
                    .join("profiles"),
            );
            candidate_roots.push(h.join(".config").join("ModrinthApp").join("profiles"));
        }
    }

    let mut targets = Vec::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();

    for profiles_root in candidate_roots {
        if !profiles_root.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&profiles_root) else {
            continue;
        };
        for entry in entries.flatten() {
            let prof_dir = entry.path();
            if !prof_dir.is_dir() {
                continue;
            }
            let replays_dir = prof_dir.join("flashback").join("replays");
            if !replays_dir.is_dir() {
                continue;
            }
            let canon = std::fs::canonicalize(&replays_dir).unwrap_or_else(|_| replays_dir.clone());
            if !seen_paths.insert(canon) {
                continue;
            }
            let folder_name = prof_dir
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("profile")
                .to_string();
            let display_name =
                read_modrinth_profile_name(&prof_dir).unwrap_or_else(|| folder_name.clone());
            targets.push(ExternalReplayTarget {
                id: format!("modrinth:{folder_name}"),
                name: format!("Modrinth: {display_name}"),
                path: replays_dir,
                source: "modrinth".to_string(),
            });
        }
    }

    targets.sort_by(|a, b| a.name.cmp(&b.name));
    targets
}

fn read_modrinth_profile_name(profile_dir: &Path) -> Option<String> {
    let json_path = profile_dir.join("profile.json");
    let raw = std::fs::read_to_string(json_path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    v.get("name")
        .and_then(|n| n.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

pub(crate) fn sanitize_name(s: &str) -> String {
    let out: String = s
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() {
        "replay".to_string()
    } else {
        out
    }
}

pub fn resolve_replay_target_dir(
    paths: &AppPaths,
    profiles: &ProfileStore,
    settings: &LauncherSettings,
    query: &str,
) -> PathBuf {
    if let Some(p) = profiles.get(query).or_else(|| profiles.find_by_name(query)) {
        return paths.instance_dir(&p.id).join("flashback").join("replays");
    }
    for t in &settings.replay_external_targets {
        if t.id.eq_ignore_ascii_case(query) || t.name.eq_ignore_ascii_case(query) {
            return t.path.clone();
        }
    }
    for t in detect_modrinth_replay_targets() {
        if t.id.eq_ignore_ascii_case(query) || t.name.eq_ignore_ascii_case(query) {
            return t.path;
        }
    }
    PathBuf::from(query)
}

pub fn resolve_spliced_replay_path(paths: &AppPaths, query: &str) -> Result<PathBuf> {
    let direct = PathBuf::from(query);
    if direct.is_file() {
        return Ok(direct);
    }
    let in_spliced = paths.replays_spliced_dir().join(query);
    if in_spliced.is_file() {
        return Ok(in_spliced);
    }
    let index = load_replay_index(paths)?;
    if let Some(rec) = index.spliced.iter().find(|r| {
        r.id == query
            || r.session_id == query
            || r.name.eq_ignore_ascii_case(query)
            || r.output_path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(query))
    }) && rec.output_path.is_file()
    {
        return Ok(rec.output_path.clone());
    }
    Err(MubError::Replay(format!(
        "Spliced replay '{query}' not found"
    )))
}

pub fn record_replay_export(paths: &AppPaths, src: &Path, dest: &Path) -> Result<()> {
    let mut index = load_replay_index(paths)?;
    let src_canon = std::fs::canonicalize(src).unwrap_or_else(|_| src.to_path_buf());
    let mut changed = false;
    for rec in &mut index.spliced {
        let rec_canon =
            std::fs::canonicalize(&rec.output_path).unwrap_or_else(|_| rec.output_path.clone());
        if rec_canon == src_canon && !rec.exported_targets.iter().any(|p| p == dest) {
            rec.exported_targets.push(dest.to_path_buf());
            changed = true;
        }
    }
    if changed {
        save_replay_index(paths, &index)?;
    }
    Ok(())
}
