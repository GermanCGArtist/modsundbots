use mub_core::DownloadProgress;

/// Format a byte count with binary units (`B`, `KB`, `MB`, `GB`).
pub fn format_bytes(bytes: u64) -> String {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const KB: f64 = 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Format elapsed / playtime seconds concisely (`1h 05m`, `12m 34s`, `45s`).
pub fn format_playtime(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        format!("{h}h {m:02}m")
    }
}

/// Format a millisecond duration concisely (`500ms`, `12.3s`, `1m 05s`).
#[allow(dead_code)]
pub fn format_duration_ms(ms: i64) -> String {
    if ms <= 0 {
        return "0s".to_string();
    }
    let total_secs = ms / 1000;
    if total_secs < 1 {
        format!("{ms}ms")
    } else if total_secs < 60 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format_playtime(total_secs as u64)
    }
}

/// Format large download/star counts (`1.2M`, `45.3K`, `820`).
pub fn format_count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Format a `DownloadProgress` line for inline progress bars.
pub fn format_dl_progress(prog: &DownloadProgress) -> String {
    match prog.total_bytes {
        Some(total) if total > 0 => {
            let pct = (prog.downloaded_bytes as f64 / total as f64 * 100.0).clamp(0.0, 100.0);
            format!(
                "{} — {:.0}% ({} / {})",
                prog.stage,
                pct,
                format_bytes(prog.downloaded_bytes),
                format_bytes(total)
            )
        }
        _ if prog.downloaded_bytes > 0 => {
            format!("{} — {}", prog.stage, format_bytes(prog.downloaded_bytes))
        }
        _ => prog.stage.clone(),
    }
}

/// Truncate a string cleanly to at most `max_chars` characters, appending `...` when trimmed.
pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(3)).collect();
        out.push_str("...");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_bytes_playtime_counts_and_truncates() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(4 * 1024), "4 KB");
        assert_eq!(format_bytes(3 * 1024 * 1024), "3.0 MB");
        assert_eq!(format_bytes(2 * 1024 * 1024 * 1024), "2.00 GB");

        assert_eq!(format_playtime(45), "45s");
        assert_eq!(format_playtime(125), "2m 5s");
        assert_eq!(format_playtime(3665), "1h 01m");

        assert_eq!(format_duration_ms(450), "450ms");
        assert_eq!(format_duration_ms(1500), "1.5s");
        assert_eq!(format_duration_ms(65000), "1m 5s");

        assert_eq!(format_count(42), "42");
        assert_eq!(format_count(1500), "1.5K");
        assert_eq!(format_count(2_500_000), "2.5M");

        assert_eq!(truncate_chars("hello", 10), "hello");
        assert_eq!(truncate_chars("abcdefghij", 7), "abcd...");
    }
}
