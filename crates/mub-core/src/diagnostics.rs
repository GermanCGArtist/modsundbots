use crate::catalog::{ContentKind, list_installed_content};
use crate::launcher::InstanceStatus;
use crate::paths::AppPaths;
use crate::profile::Profile;

/// Redact common secret patterns (access tokens, Bearer headers, GitHub PATs, key=value secrets)
/// before including logs or JVM args in a shareable diagnostics bundle.
pub fn redact_secrets(input: &str) -> String {
    let mut out = input.to_string();
    // Redact known token flags followed by a value.
    for flag in ["--accessToken", "--clientId", "--xuid"] {
        while let Some(pos) = out.find(flag) {
            let after_flag = pos + flag.len();
            let rest = &out[after_flag..];
            let sep_len = rest
                .chars()
                .take_while(|c| c.is_whitespace() || *c == '=')
                .map(char::len_utf8)
                .sum::<usize>();
            let val_start = after_flag + sep_len;
            let val = &out[val_start..];
            if val.starts_with("<redacted>") {
                break;
            }
            let val_len = val
                .chars()
                .take_while(|c| !c.is_whitespace() && *c != '"' && *c != '\'')
                .map(char::len_utf8)
                .sum::<usize>();
            if val_len == 0 {
                break;
            }
            out.replace_range(val_start..val_start + val_len, "<redacted>");
        }
    }
    // Redact key=value / key: value secrets case-insensitively.
    for key in [
        "password=",
        "token=",
        "api_key=",
        "apikey=",
        "secret=",
        "authorization: bearer ",
        "bearer ",
    ] {
        let mut search_from = 0;
        while let Some(rel) = out[search_from..].to_ascii_lowercase().find(key) {
            let val_start = search_from + rel + key.len();
            let val = &out[val_start..];
            if val.starts_with("<redacted>") {
                search_from = val_start + "<redacted>".len();
                continue;
            }
            let val_len = val
                .chars()
                .take_while(|c| {
                    !c.is_whitespace() && *c != '"' && *c != '\'' && *c != ',' && *c != ';'
                })
                .map(char::len_utf8)
                .sum::<usize>();
            if val_len == 0 {
                search_from = val_start;
                continue;
            }
            out.replace_range(val_start..val_start + val_len, "<redacted>");
            search_from = val_start + "<redacted>".len();
        }
    }
    // Redact GitHub token prefixes.
    for prefix in ["ghp_", "gho_", "ghu_", "ghs_", "github_pat_"] {
        let mut search_from = 0;
        while let Some(rel) = out[search_from..].find(prefix) {
            let start = search_from + rel;
            let len = out[start..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .map(char::len_utf8)
                .sum::<usize>();
            out.replace_range(start..start + len, "<redacted>");
            search_from = start + "<redacted>".len();
        }
    }
    out
}

/// Build a concise Markdown diagnostics bundle for a profile & optional live instance status.
pub fn build_instance_diagnostics(
    paths: &AppPaths,
    profile: &Profile,
    status: Option<&InstanceStatus>,
    account_name: Option<&str>,
) -> String {
    let mut out = String::new();
    out.push_str("# ModsUndBots Instance Diagnostics\n\n");
    out.push_str(&format!("- **MUB Version:** {}\n", crate::app_version()));
    out.push_str(&format!(
        "- **OS / Arch:** {} / {}\n",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    out.push_str(&format!(
        "- **Profile:** {} (`{}`)\n",
        profile.name, profile.id
    ));
    out.push_str(&format!("- **Kind:** {}\n", profile.kind));
    out.push_str(&format!(
        "- **Minecraft / Loader:** {} / {}\n",
        profile.mc_version, profile.mod_loader
    ));
    out.push_str(&format!(
        "- **Account:** {}\n",
        account_name.unwrap_or("(unassigned)")
    ));
    out.push_str(&format!(
        "- **Memory:** {}–{} MB\n",
        profile.memory_min_mb, profile.memory_max_mb
    ));
    out.push_str(&format!(
        "- **Java Override:** {}\n",
        profile.java_path.as_deref().unwrap_or("(auto)")
    ));
    out.push_str(&format!(
        "- **Quick Connect:** {}\n",
        profile.quick_connect.as_deref().unwrap_or("(none)")
    ));
    out.push_str(&format!(
        "- **Hide Window / Auto-Restart:** {} / {}\n",
        profile.hides_window(),
        profile.auto_restart
    ));
    if !profile.jvm_args.is_empty() {
        let redacted_args = redact_secrets(&profile.jvm_args.join(" "));
        out.push_str(&format!("- **JVM Args:** `{redacted_args}`\n"));
    }

    if let Some(st) = status {
        out.push_str("\n## Live Status\n\n");
        out.push_str(&format!("- **State:** {:?}\n", st.state));
        out.push_str(&format!(
            "- **PID:** {}\n",
            st.pid
                .map(|p| p.to_string())
                .unwrap_or_else(|| "none".into())
        ));
        out.push_str(&format!("- **Elapsed:** {}s\n", st.elapsed_secs()));
        if let Some(prog) = &st.progress {
            out.push_str(&format!("- **Progress:** {prog}\n"));
        }
    }

    out.push_str("\n## Installed Mods\n\n");
    match list_installed_content(paths, &profile.id, ContentKind::Mod) {
        Ok(items) if !items.is_empty() => {
            for item in items {
                let state = if item.enabled { "enabled" } else { "disabled" };
                let ver = item
                    .meta
                    .as_ref()
                    .map(|m| format!(" ({} {})", m.source, m.version_number))
                    .unwrap_or_default();
                out.push_str(&format!("- `{}` [{state}]{ver}\n", item.filename));
            }
        }
        Ok(_) => out.push_str("_(no mods installed)_\n"),
        Err(e) => out.push_str(&format!("_(failed listing mods: {e})_\n")),
    }

    let tail: Vec<String> = if let Some(st) = status
        && !st.logs.is_empty()
    {
        let start = st.logs.len().saturating_sub(60);
        st.logs.iter().skip(start).cloned().collect()
    } else {
        let log_file = paths.logs_dir(&profile.id).join("latest.log");
        std::fs::read_to_string(&log_file)
            .map(|raw| {
                let lines: Vec<String> = raw.lines().map(str::to_string).collect();
                let start = lines.len().saturating_sub(60);
                lines.into_iter().skip(start).collect()
            })
            .unwrap_or_default()
    };

    out.push_str("\n## Recent Logs (last 60 lines)\n\n```text\n");
    if tail.is_empty() {
        out.push_str("(no logs available)\n");
    } else {
        for line in tail {
            out.push_str(&redact_secrets(&line));
            out.push('\n');
        }
    }
    out.push_str("```\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::{ModLoader, ProfileKind};

    #[test]
    fn builds_markdown_diagnostics_bundle() {
        let dir = std::env::temp_dir().join(format!("mub-diag-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::from_root(&dir);
        let prof = Profile::new(
            "Builder01",
            ProfileKind::Bot,
            "1.21.4",
            ModLoader::Fabric {
                loader_version: "0.16.10".into(),
            },
        );
        std::fs::create_dir_all(paths.mods_dir(&prof.id)).unwrap();
        std::fs::write(paths.mods_dir(&prof.id).join("manhattan.jar"), b"jar").unwrap();

        let md = build_instance_diagnostics(&paths, &prof, None, Some("Bot01"));
        assert!(md.contains("Builder01"));
        assert!(md.contains("1.21.4"));
        assert!(md.contains("manhattan.jar"));
        assert!(md.contains("Bot01"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn redacts_tokens_passwords_and_github_pats() {
        let input = "--accessToken eyJhbGciOi.abc.def Bearer supersecret ghp_1234567890abcdef -Dproxy.password=hunter2 api_key=mykey";
        let out = redact_secrets(input);
        assert!(!out.contains("eyJhbGciOi"));
        assert!(!out.contains("supersecret"));
        assert!(!out.contains("ghp_1234567890abcdef"));
        assert!(!out.contains("hunter2"));
        assert!(!out.contains("mykey"));
        assert!(out.contains("--accessToken <redacted>"));
        assert!(out.contains("Bearer <redacted>"));
        assert!(out.contains("-Dproxy.password=<redacted>"));
        assert!(out.contains("api_key=<redacted>"));
    }
}
