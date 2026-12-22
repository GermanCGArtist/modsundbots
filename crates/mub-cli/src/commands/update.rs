use anyhow::Result;
use clap::Subcommand;
use mub_core::{LauncherSettings, detect_java_installations};

#[derive(Subcommand)]
pub enum JavaAction {
    /// Detect Java installations on this system
    Detect,
}

pub fn handle_java(action: JavaAction) {
    match action {
        JavaAction::Detect => {
            let installs = detect_java_installations();
            if installs.is_empty() {
                println!("No Java installations detected.");
            } else {
                for j in installs {
                    println!(
                        "Java {} ({}) | {} | {}",
                        j.major,
                        j.version,
                        j.vendor,
                        j.path.display()
                    );
                }
            }
        }
    }
}

pub async fn handle_update(
    check_only: bool,
    token: Option<String>,
    settings: &LauncherSettings,
) -> Result<()> {
    let effective_token = token
        .filter(|t| !t.trim().is_empty())
        .or_else(|| settings.effective_github_update_token());
    let token_ref = effective_token.as_deref();

    println!("Current version: v{}", mub_core::app_version());
    println!("Checking GitHub Releases...");
    let info = mub_core::check_for_updates(token_ref).await?;
    println!("Latest release:  {} ({})", info.tag_name, info.html_url);

    if !info.update_available {
        println!("ModsUndBots is already up to date.");
        return Ok(());
    }

    if !info.release_notes.trim().is_empty() {
        println!("\nRelease notes:\n{}", info.release_notes.trim());
    }

    if check_only {
        println!(
            "\nRun `mub update` to download and install {}.",
            info.tag_name
        );
        return Ok(());
    }

    let asset = info
        .asset_name
        .as_deref()
        .unwrap_or("(unknown asset for this OS/arch)");
    println!("\nDownloading {asset}...");
    let installed = mub_core::download_and_install_update(&info, token_ref).await?;
    println!("Successfully updated to v{}!", installed.new_version);
    for path in installed.updated_binaries {
        println!("  Updated: {}", path.display());
    }
    Ok(())
}
