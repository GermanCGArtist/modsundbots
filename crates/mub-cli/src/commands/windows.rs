use anyhow::{Context, Result, bail};
use clap::Subcommand;
use mub_core::{AppPaths, ProfileStore, RunningRecord, RunningStore, window};

#[derive(Subcommand)]
pub enum WindowsAction {
    /// List running instances and whether their window is hidden
    List,
    /// Hide the window of a running instance (name or ID)
    Hide { profile: String },
    /// Show a running instance's window and bring it to the front
    Show { profile: String },
    /// Show every hidden Java game window on this PC (safety net if the GUI crashed)
    Unhide {
        /// Required: show all of them
        #[arg(long)]
        all: bool,
    },
}

pub fn handle_windows(action: WindowsAction, paths: &AppPaths) -> Result<()> {
    let running = RunningStore::alive(&paths.running_file());
    let find = |query: &str| -> Result<RunningRecord> {
        let profiles = ProfileStore::load(&paths.profiles_file()).unwrap_or_default();
        let id = profiles
            .resolve(query)
            .map(|p| p.id.clone())
            .unwrap_or_else(|| query.to_string());
        running
            .iter()
            .find(|r| r.profile_id == id || r.profile_name.eq_ignore_ascii_case(query))
            .cloned()
            .with_context(|| format!("'{query}' is not running (or was not started by mub)"))
    };
    match action {
        WindowsAction::List => {
            if running.is_empty() {
                println!("No running instances started by mub.");
            }
            for r in &running {
                let state = match window::pid_hidden(r.pid) {
                    Some(true) => "hidden",
                    Some(false) => "shown",
                    None => "no window",
                };
                println!(
                    "{:<24} pid {:<7} {:<9} {}",
                    r.profile_name, r.pid, state, r.account_name
                );
            }
        }
        WindowsAction::Hide { profile } => {
            let r = find(&profile)?;
            let n = window::hide_pid(r.pid);
            println!("Hid {n} window(s) of {}", r.profile_name);
        }
        WindowsAction::Show { profile } => {
            let r = find(&profile)?;
            let n = window::show_pid(r.pid, true);
            println!("Showed {n} window(s) of {}", r.profile_name);
        }
        WindowsAction::Unhide { all } => {
            if !all {
                bail!("use `mub windows unhide --all` (or `mub windows show <profile>` for one)");
            }
            let n = window::unhide_all_java();
            println!("Showed {n} hidden game window(s)");
        }
    }
    Ok(())
}
