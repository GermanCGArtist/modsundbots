use std::path::Path;

use crate::profile::Profile;

/// Read whatever was appended to `path` since `offset` (restarts at 0 when the file was rotated).
pub(crate) fn read_from(path: &Path, offset: &mut u64) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    if len < *offset {
        *offset = 0;
    }
    if len == *offset {
        return None;
    }
    f.seek(SeekFrom::Start(*offset)).ok()?;
    let mut buf = Vec::new();
    f.take(len - *offset).read_to_end(&mut buf).ok()?;
    *offset = len;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Set `key:value` in a Minecraft `options.txt`, but only when the file already exists and the value differs.
pub(crate) fn ensure_option(path: &Path, key: &str, value: &str) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let prefix = format!("{key}:");
    let wanted = format!("{key}:{value}");
    let mut found = false;
    let mut changed = false;
    let mut lines: Vec<String> = text
        .lines()
        .map(|l| {
            if l.starts_with(&prefix) {
                found = true;
                if l != wanted {
                    changed = true;
                    return wanted.clone();
                }
            }
            l.to_string()
        })
        .collect();
    if !found {
        lines.push(wanted);
        changed = true;
    }
    if changed {
        let _ = crate::fs_util::atomic_write_bytes(path, (lines.join("\n") + "\n").as_bytes());
    }
}

pub(crate) fn mc_supports_quick_play(mc_version: &str) -> bool {
    let v = mc_version.trim();
    if let Some((year_str, rest)) = v.split_once('w')
        && year_str.len() == 2
        && let Ok(year) = year_str.parse::<u32>()
    {
        let week: u32 = rest
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse()
            .unwrap_or(0);
        return year > 23 || (year == 23 && week >= 14);
    }
    let core = v.split(['-', '+', ' ']).next().unwrap_or(v);
    let mut parts = core.split('.');
    let major: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(1);
    let minor: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    major >= 2 || minor >= 20
}

/// Parse a `quick_connect` address into `(host, port)`, supporting bracketed IPv6 like `[::1]:25565`.
pub(crate) fn parse_host_port(addr: &str) -> (&str, &str) {
    let trimmed = addr.trim();
    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some((host, after)) = rest.split_once(']')
    {
        let port = after
            .strip_prefix(':')
            .filter(|p| !p.is_empty())
            .unwrap_or("25565");
        return (host, port);
    }
    if trimmed.matches(':').count() == 1
        && let Some((host, port)) = trimmed.split_once(':')
    {
        let port = if port.is_empty() { "25565" } else { port };
        return (host, port);
    }
    (trimmed, "25565")
}

/// Escape a classpath value for a Java `@argfile` (quoting whitespace/backslashes).
pub(crate) fn format_classpath_argfile(classpath: &str) -> String {
    let escaped = classpath.replace('\\', "\\\\").replace('"', "\\\"");
    format!("-cp\n\"{escaped}\"\n")
}

pub(crate) fn hidden_window_jvm_args(profile: &Profile) -> Vec<&'static str> {
    if profile.hides_window() {
        vec![
            "-Dmodsundbots.hiddenWindow=true",
            "-Dmodsundbots.noMouseGrab=true",
        ]
    } else {
        Vec::new()
    }
}
