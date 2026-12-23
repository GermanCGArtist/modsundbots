mod adopted;
mod options;
mod process;
mod restart;

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use tokio::process::Child;
use tokio::sync::RwLock;

use crate::account::Account;
use crate::error::{MubError, Result};
use crate::mojang::{PreparedVersion, VersionManager};
use crate::paths::AppPaths;
use crate::profile::{LauncherSettings, ModLoader, Profile};

pub use restart::{auto_restart_backoff_secs, detect_session_restart_error};

pub(crate) const MAX_LOG_LINES: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstanceState {
    Preparing,
    Running,
    Restarting { attempt: u32, reason: String },
    Stopped { exit_code: Option<i32> },
    Failed { error: String },
}

impl InstanceState {
    /// Returns `true` while an instance is actively preparing, running, or restarting.
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            Self::Preparing | Self::Running | Self::Restarting { .. }
        )
    }
}

#[derive(Debug, Clone)]
pub struct InstanceStatus {
    pub profile_id: String,
    pub profile_name: String,
    pub account_name: String,
    pub pid: Option<u32>,
    pub state: InstanceState,
    pub progress: Option<String>,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub logs: VecDeque<String>,
    /// The game window should be hidden (parked off-screen, see `window`).
    pub hide_window: bool,
    /// Re-attached after a mub restart: no stdout capture, logs are tailed from latest.log.
    pub adopted: bool,
}

impl InstanceStatus {
    pub fn elapsed_secs(&self) -> i64 {
        let end = self.ended_at.unwrap_or_else(Utc::now);
        (end - self.started_at).num_seconds().max(0)
    }
}

#[derive(Clone)]
pub(crate) struct AutoRestartContext {
    pub paths: AppPaths,
    pub settings: LauncherSettings,
    pub profile: Profile,
    pub account: Account,
}

pub(crate) struct RunningEntry {
    pub status: InstanceStatus,
    pub child: Option<Child>,
    pub generation: u64,
    pub manual_stop: bool,
    pub auto_restart_ctx: Option<AutoRestartContext>,
    pub restart_attempts: u32,
    pub running_file: std::path::PathBuf,
}

pub(crate) fn push_log(status: &mut InstanceStatus, line: String) {
    if status.logs.len() >= MAX_LOG_LINES {
        status.logs.pop_front();
    }
    status.logs.push_back(line);
}

/// Manages many concurrent Minecraft JVM instances (player & bot accounts).
#[derive(Clone)]
pub struct InstanceManager {
    pub(crate) inner: Arc<RwLock<HashMap<String, RunningEntry>>>,
    pub(crate) versions: VersionManager,
}

impl Default for InstanceManager {
    fn default() -> Self {
        Self::new()
    }
}

impl InstanceManager {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(HashMap::new())),
            versions: VersionManager::new(),
        }
    }

    /// Snapshot status of all tracked instances.
    pub async fn list_statuses(&self) -> Vec<InstanceStatus> {
        let map = self.inner.read().await;
        map.values().map(|e| e.status.clone()).collect()
    }

    pub async fn get_status(&self, profile_id: &str) -> Option<InstanceStatus> {
        let map = self.inner.read().await;
        map.get(profile_id).map(|e| e.status.clone())
    }

    pub async fn is_running(&self, profile_id: &str) -> bool {
        let map = self.inner.read().await;
        map.get(profile_id)
            .is_some_and(|e| e.status.state.is_active())
    }

    pub async fn clear_logs(&self, profile_id: &str) {
        let mut map = self.inner.write().await;
        if let Some(entry) = map.get_mut(profile_id) {
            entry.status.logs.clear();
        }
    }

    pub(crate) async fn mark_failed_gen(&self, profile_id: &str, generation: u64, error: String) {
        let mut map = self.inner.write().await;
        if let Some(entry) = map.get_mut(profile_id)
            && entry.generation == generation
        {
            entry.status.progress = None;
            entry.status.ended_at = Some(Utc::now());
            entry.status.state = InstanceState::Failed {
                error: error.clone(),
            };
            push_log(&mut entry.status, format!("[MUB] ERROR: {error}"));
        }
    }
}

/// Download and prepare a profile's Minecraft version, libraries, assets,
/// natives, and mod loader without spawning the JVM.
pub async fn prepare_profile_version<F>(
    paths: &AppPaths,
    settings: &LauncherSettings,
    profile: &Profile,
    java_bin: &str,
    on_progress: F,
) -> Result<PreparedVersion>
where
    F: Fn(String) + Send + Sync + Clone + 'static,
{
    let vm = VersionManager::new();
    prepare_profile_version_with(&vm, paths, settings, profile, java_bin, on_progress).await
}

pub(crate) async fn prepare_profile_version_with<F>(
    vm: &VersionManager,
    paths: &AppPaths,
    settings: &LauncherSettings,
    profile: &Profile,
    java_bin: &str,
    on_progress: F,
) -> Result<PreparedVersion>
where
    F: Fn(String) + Send + Sync + Clone + 'static,
{
    let natives_dir = paths.natives_dir(&profile.id);
    let game_dir = paths.instance_dir(&profile.id);
    tokio::fs::create_dir_all(&game_dir).await?;

    match &profile.mod_loader {
        ModLoader::Vanilla => {
            vm.prepare_vanilla(
                paths,
                &profile.mc_version,
                &natives_dir,
                settings.max_concurrent_downloads,
                on_progress,
            )
            .await
        }
        ModLoader::Fabric { loader_version } => {
            vm.prepare_fabric(
                paths,
                &profile.mc_version,
                loader_version,
                &natives_dir,
                settings.max_concurrent_downloads,
                on_progress,
            )
            .await
        }
        ModLoader::Quilt { loader_version } => {
            vm.prepare_quilt(
                paths,
                &profile.mc_version,
                loader_version,
                &natives_dir,
                settings.max_concurrent_downloads,
                on_progress,
            )
            .await
        }
        ModLoader::NeoForge { loader_version } => {
            vm.prepare_neoforge(
                paths,
                &profile.mc_version,
                loader_version,
                &natives_dir,
                settings.max_concurrent_downloads,
                java_bin,
                on_progress,
            )
            .await
        }
        ModLoader::Forge { loader_version } => Err(MubError::Launch(format!(
            "Forge ({loader_version}) automated installer is not supported yet; consider NeoForge, Fabric, or Quilt, or install Forge manually."
        ))),
    }
}

#[cfg(test)]
mod window_option_tests {
    use super::*;
    use crate::profile::{ModLoader, ProfileKind};
    use options::{ensure_option, hidden_window_jvm_args};

    #[test]
    fn ensure_option_replaces_appends_and_skips_missing_file() {
        let dir = std::env::temp_dir().join(format!("mub-opt-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("options.txt");

        ensure_option(&f, "inactivityFpsLimit", "\"afk\"");
        assert!(
            !f.exists(),
            "a missing options.txt is left for the game to create"
        );

        std::fs::write(
            &f,
            "version:4000\ninactivityFpsLimit:\"minimized\"\nmaxFps:120\n",
        )
        .unwrap();
        ensure_option(&f, "inactivityFpsLimit", "\"afk\"");
        let t = std::fs::read_to_string(&f).unwrap();
        assert!(
            t.contains("inactivityFpsLimit:\"afk\"")
                && t.contains("maxFps:120")
                && !t.contains("minimized")
        );

        std::fs::write(&f, "version:4000\n").unwrap();
        ensure_option(&f, "inactivityFpsLimit", "\"afk\"");
        assert!(
            std::fs::read_to_string(&f)
                .unwrap()
                .ends_with("inactivityFpsLimit:\"afk\"\n")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bots_hide_by_default_players_do_not() {
        let mut bot = Profile::new("b", ProfileKind::Bot, "26.3", ModLoader::Vanilla);
        let player = Profile::new("p", ProfileKind::Player, "26.3", ModLoader::Vanilla);
        assert!(bot.hides_window());
        assert!(!player.hides_window());
        bot.hide_window = Some(false);
        assert!(!bot.hides_window());
        let mut v = serde_json::to_value(&player).unwrap();
        v.as_object_mut().unwrap().remove("hide_window");
        let back: Profile = serde_json::from_value(v).unwrap();
        assert_eq!(back.hide_window, None);
    }

    #[test]
    fn hidden_window_emits_no_mouse_grab_and_disables_pause_on_lost_focus() {
        let bot = Profile::new("b", ProfileKind::Bot, "26.3", ModLoader::Vanilla);
        let player = Profile::new("p", ProfileKind::Player, "26.3", ModLoader::Vanilla);
        assert_eq!(
            hidden_window_jvm_args(&bot),
            vec![
                "-Dmodsundbots.hiddenWindow=true",
                "-Dmodsundbots.noMouseGrab=true"
            ]
        );
        assert!(hidden_window_jvm_args(&player).is_empty());

        let dir = std::env::temp_dir().join(format!("mub-pause-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("options.txt");
        std::fs::write(&f, "version:4000\npauseOnLostFocus:true\n").unwrap();
        ensure_option(&f, "pauseOnLostFocus", "false");
        let text = std::fs::read_to_string(&f).unwrap();
        assert!(text.contains("pauseOnLostFocus:false\n"));
        assert!(!text.contains("pauseOnLostFocus:true"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn detect_session_restart_error_matches_expected_lines() {
        assert_eq!(
            detect_session_restart_error(
                "[12:00:01] [Render thread/INFO]: Failed to login: Invalid session (Try restarting your game and the launcher)"
            ),
            Some("Invalid session")
        );
        assert_eq!(
            detect_session_restart_error("Disconnected: INVALID SESSION"),
            Some("Invalid session")
        );
        assert_eq!(
            detect_session_restart_error("Authentication failed. Try restarting your client."),
            Some("Restart client required")
        );
        assert_eq!(
            detect_session_restart_error("Your session has expired."),
            Some("Session has expired")
        );
        assert_eq!(
            detect_session_restart_error("Disconnecting Bot01: Failed to verify username!"),
            Some("Failed to verify username")
        );
        assert_eq!(
            detect_session_restart_error("Not authenticated with Minecraft.net"),
            Some("Not authenticated with Minecraft.net")
        );
        assert_eq!(
            detect_session_restart_error("[MUB] Detected Invalid session in logs; restarting"),
            None
        );
        assert_eq!(
            detect_session_restart_error(
                "[12:00:01] [Render thread/INFO]: [CHAT] <Player> invalid"
            ),
            None
        );
        for chat in [
            "[12:00:01] [Render thread/INFO]: [CHAT] <Player> invalid session",
            "[12:00:01] [Render thread/INFO]: [System] [CHAT] Player whispers: your session has expired",
            "[12:00:01] [Render thread/INFO] (Minecraft) [Not Secure] [CHAT] <P> Failed to verify username!",
        ] {
            assert_eq!(detect_session_restart_error(chat), None, "{chat}");
        }
        assert_eq!(
            detect_session_restart_error(
                "[12:00:01] [Render thread/INFO]: Connection lost: Timed out"
            ),
            None
        );
    }

    #[test]
    fn auto_restart_backoff_and_profile_serde_defaults() {
        assert_eq!(auto_restart_backoff_secs(1), 5);
        assert_eq!(auto_restart_backoff_secs(2), 10);
        assert_eq!(auto_restart_backoff_secs(3), 20);
        assert_eq!(auto_restart_backoff_secs(4), 40);
        assert_eq!(auto_restart_backoff_secs(5), 60);
        assert_eq!(auto_restart_backoff_secs(9), 60);

        let mut bot = Profile::new("bot", ProfileKind::Bot, "1.21.4", ModLoader::Vanilla);
        assert!(!bot.auto_restart);
        let mut v = serde_json::to_value(&bot).unwrap();
        v.as_object_mut().unwrap().remove("auto_restart");
        let legacy: Profile = serde_json::from_value(v).unwrap();
        assert!(!legacy.auto_restart);

        bot.auto_restart = true;
        let roundtrip: Profile =
            serde_json::from_value(serde_json::to_value(&bot).unwrap()).unwrap();
        assert!(roundtrip.auto_restart);
    }

    #[test]
    fn account_proactive_refresh_checks_msa_and_remaining_time() {
        let mut offline = Account::new_offline("Bot01", crate::account::AccountRole::Bot);
        assert!(!offline.needs_proactive_refresh(chrono::Duration::hours(6)));

        offline.msa_refresh_token = Some("refresh-tok".into());
        assert!(offline.needs_proactive_refresh(chrono::Duration::hours(6)));

        offline.mc_access_token = Some("mc-tok".into());
        offline.mc_token_expires_at = Some(Utc::now() + chrono::Duration::hours(2));
        assert!(offline.is_token_valid());
        assert!(offline.needs_proactive_refresh(chrono::Duration::hours(6)));

        offline.mc_token_expires_at = Some(Utc::now() + chrono::Duration::hours(12));
        assert!(!offline.needs_proactive_refresh(chrono::Duration::hours(6)));
    }

    #[test]
    fn parse_host_port_handles_ipv4_hostnames_and_ipv6() {
        use options::{format_classpath_argfile, parse_host_port};

        assert_eq!(
            parse_host_port("play.example.net"),
            ("play.example.net", "25565")
        );
        assert_eq!(
            parse_host_port("play.example.net:25566"),
            ("play.example.net", "25566")
        );
        assert_eq!(parse_host_port("127.0.0.1:25570"), ("127.0.0.1", "25570"));
        assert_eq!(parse_host_port("[::1]:25565"), ("::1", "25565"));
        assert_eq!(parse_host_port("[2001:db8::1]"), ("2001:db8::1", "25565"));
        assert_eq!(parse_host_port("::1"), ("::1", "25565"));
        assert_eq!(parse_host_port("localhost:"), ("localhost", "25565"));

        let argfile = format_classpath_argfile(r"C:\My Games\a.jar;C:\My Games\b.jar");
        assert!(argfile.starts_with("-cp\n\"C:\\\\My Games\\\\a.jar;C:\\\\My Games\\\\b.jar\"\n"));
    }
}
