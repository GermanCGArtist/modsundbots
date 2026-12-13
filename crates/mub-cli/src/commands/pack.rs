use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use mub_core::{
    AppPaths, CurseForgeClient, LauncherSettings, ProfileStore, export_mrpack,
    import_curseforge_pack, import_mrpack,
};

use super::resolve_profile_or_err;
use crate::CliKind;

#[derive(Subcommand)]
pub enum PackAction {
    /// Import a .mrpack or CurseForge .zip modpack into a new profile
    Import {
        file: PathBuf,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, value_enum, default_value_t = CliKind::Player)]
        kind: CliKind,
    },
    /// Export a profile and its tracked content/overrides to a .mrpack archive
    Export {
        profile: String,
        output: PathBuf,
        #[arg(long, default_value = "1.0.0")]
        version: String,
        #[arg(long)]
        summary: Option<String>,
    },
}

pub async fn handle_pack(
    action: PackAction,
    paths: &AppPaths,
    settings: &LauncherSettings,
) -> Result<()> {
    let mut prof_store = ProfileStore::load(&paths.profiles_file())?;

    match action {
        PackAction::Import { file, name, kind } => {
            if !file.is_file() {
                bail!("Modpack file '{}' does not exist", file.display());
            }
            let ext = file
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();

            let res = match ext.as_str() {
                "mrpack" => {
                    import_mrpack(
                        paths,
                        &file,
                        name.as_deref(),
                        kind.into(),
                        settings.max_concurrent_downloads,
                        |msg| println!("{msg}"),
                    )
                    .await?
                }
                "zip" => {
                    let cf_key = settings.effective_curseforge_api_key().context(
                        "Importing a CurseForge .zip pack requires a CurseForge API key (set curseforge_api_key in settings.json or MUB_CURSEFORGE_API_KEY).",
                    )?;
                    let cf_client = CurseForgeClient::new(cf_key);
                    import_curseforge_pack(
                        paths,
                        &file,
                        &cf_client,
                        name.as_deref(),
                        kind.into(),
                        settings.max_concurrent_downloads,
                        |msg| println!("{msg}"),
                    )
                    .await?
                }
                _ => bail!(
                    "Unsupported modpack file '{}': expected .mrpack or .zip",
                    file.display()
                ),
            };

            println!(
                "Imported '{}' ({}) — {} file(s) downloaded, {} override(s) extracted.",
                res.profile.name, res.profile.id, res.downloaded_files, res.extracted_overrides
            );
            for rf in &res.restricted_files {
                eprintln!(
                    "Warning: '{}' has third-party distribution disabled; download manually at {}",
                    rf.filename, rf.website_url
                );
            }
            prof_store.upsert(res.profile);
            prof_store.save(&paths.profiles_file())?;
        }
        PackAction::Export {
            profile,
            output,
            version,
            summary,
        } => {
            let p = resolve_profile_or_err(&prof_store, &profile)?;
            export_mrpack(paths, p, &output, &version, summary.as_deref())?;
            println!("Exported '{}' to {}", p.name, output.display());
        }
    }

    Ok(())
}
