//! Minecraft versions installed in the launcher's folder.

use std::path::PathBuf;

use crate::paths::AppPaths;

/// Scan `<shared>/versions/<ver>/<ver>.jar` and return `(mc_version, jar_path)` sorted newest-first.
pub fn list_installed_client_jars(paths: &AppPaths) -> Vec<(String, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(paths.versions_dir()) else {
        return Vec::new();
    };
    let mut jars = Vec::new();
    for entry in rd.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let Some(ver) = dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let jar = dir.join(format!("{ver}.jar"));
        if jar.is_file() {
            jars.push((ver.to_string(), jar));
        }
    }
    jars.sort_by(|a, b| compare_mc_versions(&b.0, &a.0));
    jars
}

fn compare_mc_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let parse = |s: &str| -> (Vec<u32>, bool) {
        let is_release =
            !s.contains('-') && !s.contains("pre") && !s.contains("rc") && !s.contains('w');
        let nums = s
            .split(|c: char| !c.is_ascii_digit())
            .filter(|p| !p.is_empty())
            .filter_map(|p| p.parse::<u32>().ok())
            .collect();
        (nums, is_release)
    };
    let (na, ra) = parse(a);
    let (nb, rb) = parse(b);
    na.cmp(&nb).then_with(|| ra.cmp(&rb)).then_with(|| a.cmp(b))
}
