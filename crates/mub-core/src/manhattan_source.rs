//! Fetch, build, cache, and inspect standalone `manhattan-engine` worker binaries
//! straight from GitHub by branch, tag, or commit SHA — without rebuilding ModsUndBots.

use std::fs::{self, File};
use std::io::{self, Cursor};
use std::path::PathBuf;
use std::process::Stdio;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use zip::ZipArchive;

use crate::fs_util::{atomic_write_json, configure_background_tokio_command};
use crate::http;
use crate::paths::AppPaths;

pub const DEFAULT_MANHATTAN_REPO: &str = "GermanCGArtist/Manhattan";
pub const DEFAULT_MANHATTAN_BRANCH: &str = "codex/manhattan-rust";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManhattanCommitRef {
    pub sha: String,
    pub short_sha: String,
    pub date: String,
    pub message: String,
    pub author: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManhattanInstalledBuild {
    /// Directory / cache identifier (sanitized short SHA or ref label).
    pub id: String,
    pub repo: String,
    pub git_ref: String,
    pub sha: String,
    pub message: String,
    pub built_at: String,
    pub binary_path: PathBuf,
}

#[derive(Deserialize)]
struct GhBranch {
    name: String,
}

#[derive(Deserialize)]
struct GhCommit {
    sha: String,
    commit: GhCommitInner,
}

#[derive(Deserialize)]
struct GhCommitInner {
    message: String,
    committer: GhCommitAuthor,
    author: GhCommitAuthor,
}

#[derive(Deserialize)]
struct GhCommitAuthor {
    name: String,
    date: String,
}

pub fn manhattan_bin_name() -> &'static str {
    if cfg!(windows) {
        "manhattan-engine.exe"
    } else {
        "manhattan-engine"
    }
}

pub fn manhattan_builds_dir(paths: &AppPaths) -> PathBuf {
    paths.shared_dir().join("manhattan").join("builds")
}

pub fn manhattan_src_dir(paths: &AppPaths) -> PathBuf {
    paths.shared_dir().join("manhattan").join("src")
}

fn sanitize_id(raw: &str) -> String {
    let s: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = s.trim_matches('-');
    if trimmed.is_empty() {
        "custom".to_string()
    } else {
        trimmed.chars().take(48).collect()
    }
}

/// Detect whether `cargo` is installed locally and return its version string.
pub async fn detect_local_cargo() -> Option<String> {
    let mut cmd = Command::new("cargo");
    configure_background_tokio_command(&mut cmd);
    cmd.arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let out = cmd.output().await.ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn attach_gh_auth(req: reqwest::RequestBuilder, gh_token: Option<&str>) -> reqwest::RequestBuilder {
    let req = req.header("Accept", "application/vnd.github+json");
    if let Some(tok) = gh_token.map(str::trim).filter(|t| !t.is_empty()) {
        req.bearer_auth(tok)
    } else {
        req
    }
}

/// List branch names for a GitHub repository (defaults to `GermanCGArtist/Manhattan`).
pub async fn list_manhattan_branches(repo: &str, gh_token: Option<&str>) -> Result<Vec<String>> {
    let repo = repo.trim().trim_matches('/');
    ensure!(
        repo.contains('/'),
        "Repository must be in 'owner/name' format"
    );
    let url = format!("https://api.github.com/repos/{repo}/branches?per_page=100");
    let client = http::api_client()?;
    let resp = attach_gh_auth(client.get(&url), gh_token)
        .send()
        .await
        .with_context(|| format!("Failed to reach GitHub API for {repo}"))?
        .error_for_status()
        .with_context(|| format!("GitHub API rejected branches request for {repo}"))?;
    let branches: Vec<GhBranch> = resp.json().await?;
    let mut names: Vec<String> = branches.into_iter().map(|b| b.name).collect();
    names.sort();
    Ok(names)
}

/// List recent commits on a branch/tag/SHA for a GitHub repository.
pub async fn list_manhattan_commits(
    repo: &str,
    git_ref: &str,
    gh_token: Option<&str>,
    limit: usize,
) -> Result<Vec<ManhattanCommitRef>> {
    let repo = repo.trim().trim_matches('/');
    let git_ref = git_ref.trim();
    ensure!(
        repo.contains('/'),
        "Repository must be in 'owner/name' format"
    );
    ensure!(!git_ref.is_empty(), "Branch or ref cannot be empty");
    let per_page = limit.clamp(1, 50);
    let url =
        format!("https://api.github.com/repos/{repo}/commits?sha={git_ref}&per_page={per_page}");
    let client = http::api_client()?;
    let resp = attach_gh_auth(client.get(&url), gh_token)
        .send()
        .await
        .with_context(|| format!("Failed to fetch commits for {repo}@{git_ref}"))?
        .error_for_status()
        .with_context(|| format!("GitHub API rejected commits request for {repo}@{git_ref}"))?;
    let commits: Vec<GhCommit> = resp.json().await?;
    Ok(commits
        .into_iter()
        .map(|c| {
            let short_sha = c.sha.chars().take(7).collect();
            let date = c.commit.committer.date.chars().take(10).collect();
            let message = c
                .commit
                .message
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            ManhattanCommitRef {
                sha: c.sha,
                short_sha,
                date,
                message,
                author: c.commit.author.name,
            }
        })
        .collect())
}

/// List cached upstream `manhattan-engine` builds under `shared/manhattan/builds/`.
pub fn list_installed_manhattan_builds(paths: &AppPaths) -> Vec<ManhattanInstalledBuild> {
    let dir = manhattan_builds_dir(paths);
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        let meta_path = p.join("meta.json");
        let Ok(raw) = fs::read_to_string(&meta_path) else {
            continue;
        };
        let Ok(mut build) = serde_json::from_str::<ManhattanInstalledBuild>(&raw) else {
            continue;
        };
        let expected_bin = p.join(manhattan_bin_name());
        if expected_bin.is_file() {
            build.binary_path = expected_bin;
            out.push(build);
        }
    }
    out.sort_by(|a, b| b.built_at.cmp(&a.built_at));
    out
}

/// Resolve the executable path for a cached build ID (e.g. `"203ab88"` or `"build:203ab88"`).
pub fn resolve_manhattan_build(paths: &AppPaths, source: &str) -> Option<ManhattanInstalledBuild> {
    let id = source.strip_prefix("build:").unwrap_or(source).trim();
    if id.is_empty() || id == "builtin" {
        return None;
    }
    list_installed_manhattan_builds(paths)
        .into_iter()
        .find(|b| b.id == id)
}

/// Delete a cached upstream build directory.
pub fn delete_manhattan_build(paths: &AppPaths, build_id: &str) -> Result<()> {
    let id = build_id.strip_prefix("build:").unwrap_or(build_id).trim();
    ensure!(!id.is_empty(), "Empty build ID");
    let target = manhattan_builds_dir(paths).join(sanitize_id(id));
    if target.exists() {
        fs::remove_dir_all(&target)?;
    }
    Ok(())
}

/// Download a GitHub zipball for `repo@git_ref`, extract its `rust/` workspace, build
/// `manhattan-engine` in release mode, and cache the resulting binary.
pub async fn build_manhattan_from_github(
    paths: &AppPaths,
    repo: &str,
    git_ref: &str,
    commit_message: &str,
    gh_token: Option<&str>,
    mut on_log: impl FnMut(String) + Send,
) -> Result<ManhattanInstalledBuild> {
    let repo = repo.trim().trim_matches('/');
    let git_ref = git_ref.trim();
    ensure!(
        repo.contains('/'),
        "Repository must be in 'owner/name' format"
    );
    ensure!(!git_ref.is_empty(), "Branch, tag, or commit SHA required");

    let cargo_ver = detect_local_cargo().await.context(
        "Local Rust toolchain ('cargo') was not found on PATH. Install rustup/cargo to build upstream Manhattan commits from GitHub.",
    )?;
    on_log(format!("Using {cargo_ver}"));

    // Resolve exact SHA from GitHub so cache IDs are always deterministic.
    let client = http::api_client()?;
    let commit_url = format!("https://api.github.com/repos/{repo}/commits/{git_ref}");
    let resolved_sha = match attach_gh_auth(client.get(&commit_url), gh_token)
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r
            .json::<GhCommit>()
            .await
            .map(|c| c.sha)
            .unwrap_or_else(|_| git_ref.to_string()),
        _ => git_ref.to_string(),
    };
    let short_sha: String = resolved_sha.chars().take(7).collect();
    let build_id = sanitize_id(&short_sha);

    let zip_url = format!("https://api.github.com/repos/{repo}/zipball/{resolved_sha}");
    on_log(format!("Downloading {repo}@{build_id} from GitHub..."));
    let dl = http::download_client()?;
    let bytes = attach_gh_auth(dl.get(&zip_url), gh_token)
        .send()
        .await
        .with_context(|| format!("Failed to download zipball for {repo}@{build_id}"))?
        .error_for_status()
        .with_context(|| format!("GitHub returned error for zipball {repo}@{build_id}"))?
        .bytes()
        .await?;
    on_log(format!(
        "Downloaded {:.1} MiB — extracting rust/ workspace...",
        bytes.len() as f64 / (1024.0 * 1024.0)
    ));

    let src_root = manhattan_src_dir(paths).join(&build_id);
    if src_root.exists() {
        let _ = fs::remove_dir_all(&src_root);
    }
    fs::create_dir_all(&src_root)?;

    let src_root_c = src_root.clone();
    let extracted_rust_dir = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
        let cursor = Cursor::new(bytes);
        let mut archive = ZipArchive::new(cursor)?;
        let rust_out = src_root_c.join("rust");
        fs::create_dir_all(&rust_out)?;
        let mut count = 0usize;
        for i in 0..archive.len() {
            let mut file = archive.by_index(i)?;
            let name = file.name().to_string();
            // GitHub zipballs wrap everything in `<repo>-<sha>/...`.
            let Some(after_root) = name.split_once('/').map(|(_, rest)| rest) else {
                continue;
            };
            let Some(rel) = after_root.strip_prefix("rust/") else {
                continue;
            };
            if rel.is_empty() {
                continue;
            }
            let out_path = rust_out.join(rel);
            if !out_path.starts_with(&rust_out) {
                continue;
            }
            if file.is_dir() {
                fs::create_dir_all(&out_path)?;
            } else {
                if let Some(parent) = out_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                let mut out_file = File::create(&out_path)?;
                io::copy(&mut file, &mut out_file)?;
                count += 1;
            }
        }
        if count == 0 {
            bail!(
                "No 'rust/' directory found in this ref. Make sure you selected a Rust branch such as '{DEFAULT_MANHATTAN_BRANCH}'."
            );
        }
        Ok(rust_out)
    })
    .await
    .map_err(|e| anyhow::anyhow!("Extract task failed: {e}"))??;

    if !extracted_rust_dir.join("Cargo.toml").is_file() {
        let _ = fs::remove_dir_all(&src_root);
        bail!(
            "Extracted rust/ folder does not contain Cargo.toml — select a Manhattan Rust branch/commit."
        );
    }

    on_log(format!(
        "Running: cargo build --release --bin manhattan-engine (in {})",
        extracted_rust_dir.display()
    ));
    let mut cmd = Command::new("cargo");
    configure_background_tokio_command(&mut cmd);
    cmd.current_dir(&extracted_rust_dir)
        .args(["build", "--release", "--bin", "manhattan-engine"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .context("Failed to spawn cargo build for manhattan-engine")?;

    let stderr = child.stderr.take();
    let stdout = child.stdout.take();
    let (log_tx, mut log_rx) = tokio::sync::mpsc::unbounded_channel::<String>();

    let tx_out = log_tx.clone();
    let t_out = tokio::spawn(async move {
        if let Some(s) = stdout {
            let mut lines = BufReader::new(s).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let _ = tx_out.send(line);
            }
        }
    });
    let tx_err = log_tx.clone();
    let t_err = tokio::spawn(async move {
        if let Some(s) = stderr {
            let mut lines = BufReader::new(s).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let _ = tx_err.send(line);
            }
        }
    });
    drop(log_tx);

    while let Some(line) = log_rx.recv().await {
        on_log(line);
    }
    let _ = t_out.await;
    let _ = t_err.await;

    let status = child.wait().await?;
    if !status.success() {
        let _ = fs::remove_dir_all(&src_root);
        bail!("cargo build failed with exit code {status}");
    }

    let built_bin = extracted_rust_dir
        .join("target")
        .join("release")
        .join(manhattan_bin_name());
    ensure!(
        built_bin.is_file(),
        "Build finished but expected binary not found at {}",
        built_bin.display()
    );

    let dest_dir = manhattan_builds_dir(paths).join(&build_id);
    fs::create_dir_all(&dest_dir)?;
    let dest_bin = dest_dir.join(manhattan_bin_name());
    fs::copy(&built_bin, &dest_bin)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&dest_bin)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&dest_bin, perms)?;
    }

    let build = ManhattanInstalledBuild {
        id: build_id.clone(),
        repo: repo.to_string(),
        git_ref: git_ref.to_string(),
        sha: resolved_sha,
        message: commit_message.to_string(),
        built_at: chrono::Utc::now().to_rfc3339(),
        binary_path: dest_bin,
    };
    let _ = atomic_write_json(&dest_dir.join("meta.json"), &build);
    let _ = fs::remove_dir_all(&src_root);
    on_log(format!("Cached Manhattan build '{build_id}' successfully!"));
    Ok(build)
}
