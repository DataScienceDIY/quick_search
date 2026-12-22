//! Small display formatters shared across tabs.

use quicksearch_core::indexing::{MaintenanceStep, PrepStep};

/// Human-readable byte size in decimal units (1 KB = 1000 bytes): `999 B`,
/// `1.2 KB`, `4.7 MB`, `1.3 GB`.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    // 999.95 is the smallest value `{:.1}` rounds to 1000.0, so the unit
    // moves up before the rounding could print `1000.0 KB`.
    while value >= 999.95 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} B", bytes)
    } else {
        format!("{:.1} {}", value, UNITS[unit])
    }
}

/// `YYYY-MM-DD HH:MM` in local time; raw seconds if out of range.
pub fn fmt_mtime(unix_secs: i64) -> String {
    use chrono::TimeZone;
    match chrono::Local.timestamp_opt(unix_secs, 0) {
        chrono::LocalResult::Single(dt) => dt.format("%Y-%m-%d %H:%M").to_string(),
        _ => unix_secs.to_string(),
    }
}

/// "just now", "5 min ago", "3 h ago", then `YYYY-MM-DD HH:MM`.
pub fn fmt_ago(unix_secs: u64) -> String {
    let age = quicksearch_core::log::now_unix().saturating_sub(unix_secs);
    if age < 60 {
        "just now".to_string()
    } else if age < 3600 {
        format!("{} min ago", age / 60)
    } else if age < 86_400 {
        format!("{} h ago", age / 3600)
    } else {
        fmt_mtime(unix_secs as i64)
    }
}

/// An interval as a phrase to follow "every": `90 min`, `24 h`, `3 days`.
pub fn fmt_interval(minutes: u64) -> String {
    // The same clamp `coordinator::inner::periodic_due` applies; the two
    // must not describe different behavior.
    let minutes = minutes.max(1);
    if minutes < 60 {
        return format!("{} min", minutes);
    }
    if minutes.is_multiple_of(1440) {
        let days = minutes / 1440;
        return if days == 1 {
            // "24 h", not "1 day": a staleness window reads better in hours.
            "24 h".to_string()
        } else {
            format!("{} days", days)
        };
    }
    if minutes.is_multiple_of(60) {
        return format!("{} h", minutes / 60);
    }
    format!("{} h {} min", minutes / 60, minutes % 60)
}

/// `1,234,567`.
///
/// Read as well as written: the byte fields in Settings are *edited* in this
/// form, so [`parse_grouped`] has to take back whatever this puts out.
pub fn group_thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// [`group_thousands`] read back, whether or not the separators were typed:
/// `52,428,800`, `52428800` and `52 428 800` are one number.
///
/// `None` for anything that is not a whole number, including the empty
/// string a half-cleared field holds. A `DragValue` whose parser declines
/// keeps the value it had, so a number being retyped cannot land in the
/// config as a zero on its way through.
pub fn parse_grouped(text: &str) -> Option<u64> {
    // Every separator someone might type or paste in, including the narrow
    // no-break space a spreadsheet copies out.
    let digits: String = text
        .chars()
        .filter(|&c| !(c == ',' || c == '_' || c == '\u{202f}' || c.is_whitespace()))
        .collect();
    // `parse` alone would take a leading `+`.
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // `parse` turns down the empty string and anything past `u64::MAX`.
    digits.parse().ok()
}

/// `1,234 / 5,678 (22%)`; `percent` runs 0..=100.
pub fn fmt_progress(done: usize, total: usize, percent: impl Into<f64>) -> String {
    format!(
        "{} / {} ({:.0}%)",
        group_thousands(done as u64),
        group_thousands(total as u64),
        percent.into()
    )
}

/// Files/sec. A nonzero rate never renders as "0.0": slow rates go per-minute.
pub fn fmt_rate(files_per_sec: f64) -> String {
    if files_per_sec <= 0.0 {
        "0 files/s".to_string()
    } else if files_per_sec >= 10.0 {
        format!("{:.0} files/s", files_per_sec)
    } else if files_per_sec >= 1.0 {
        format!("{:.1} files/s", files_per_sec)
    } else {
        format!("{:.0} files/min", (files_per_sec * 60.0).max(1.0))
    }
}

/// Search duration: milliseconds under a second, seconds above.
pub fn fmt_elapsed(d: std::time::Duration) -> String {
    let ms = d.as_millis();
    if ms >= 1000 {
        format!("{:.1} s", d.as_secs_f64())
    } else {
        format!("{} ms", ms)
    }
}

/// Search timing: time to the first result, then to the last pass. A search
/// that matched nothing has no first result, and reads as the total alone.
pub fn fmt_search_times(first: Option<std::time::Duration>, total: std::time::Duration) -> String {
    match first {
        Some(first) => format!("{} / {}", fmt_elapsed(first), fmt_elapsed(total)),
        None => fmt_elapsed(total),
    }
}

/// A running clock: `0:07`, `4:32`, `1:04:12`; fixed-width seconds.
pub fn fmt_duration_clock(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{}:{:02}:{:02}", h, m, s)
    } else {
        format!("{}:{:02}", m, s)
    }
}

/// The index upkeep a run is inside, in the words a user reads. Every one of
/// these freezes the per-file counters for as long as it runs.
pub fn fmt_maintenance(step: MaintenanceStep) -> &'static str {
    match step {
        MaintenanceStep::Checkpoint => "Compacting the write-ahead log…",
        MaintenanceStep::RemovingStale => "Removing entries for deleted files…",
        MaintenanceStep::MergingText => "Merging the text index…",
        MaintenanceStep::RootCounts => "Updating folder totals…",
        MaintenanceStep::SizeLimit => "Applying the file-size limit…",
    }
}

/// The label of the reconcile pass, in the status bar and the Manage tab.
pub const REBUILDING_FTS_CACHE: &str = "Rebuilding FTS cache";

/// A run's prologue step, in the words a user reads.
pub fn fmt_prep_step(step: &PrepStep) -> &'static str {
    match step {
        PrepStep::OpeningIndex => "Opening the index…",
        PrepStep::Reconciling(_) => REBUILDING_FTS_CACHE,
        PrepStep::Starting => "Getting the index ready…",
    }
}

/// What a finished reconciliation did, in one line. A zero clause is left
/// out, and a pass that changed nothing still reports that it ran.
pub fn fmt_reconcile_summary(deleted: usize, recontented: usize) -> String {
    let entries = |n: usize| {
        format!(
            "{} {}",
            group_thousands(n as u64),
            if n == 1 { "entry" } else { "entries" }
        )
    };
    let mut parts: Vec<String> = Vec::new();
    if deleted > 0 {
        parts.push(format!("{} removed", entries(deleted)));
    }
    if recontented > 0 {
        parts.push(format!("{} re-examined", entries(recontented)));
    }
    if parts.is_empty() {
        return "Configuration change applied".to_string();
    }
    format!("Configuration change applied · {}", parts.join(" · "))
}

/// " (process N)" when the holder's pid is known, for the already-running
/// messages.
pub fn held_by(pid: Option<u32>) -> String {
    pid.map(|pid| format!(" (process {})", pid))
        .unwrap_or_default()
}

/// Middle-truncate to at most `max_chars` characters, `Ui`-free; rows with a
/// pixel budget use the width-aware `ui_util::middle_elide`.
pub fn middle_truncate(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars || max_chars < 5 {
        return s.to_string();
    }
    let keep = max_chars - 1;
    let head = keep / 2;
    let tail = keep - head;
    let mut out: String = chars[..head].iter().collect();
    out.push('…');
    out.extend(&chars[chars.len() - tail..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_holder_s_pid_is_named_when_known() {
        assert_eq!(held_by(Some(4242)), " (process 4242)");
        assert_eq!(held_by(None), "");
    }

    #[test]
    fn sizes_use_decimal_units_with_one_decimal() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(999), "999 B");
        assert_eq!(human_size(1200), "1.2 KB");
        assert_eq!(human_size(4_700_000), "4.7 MB");
        assert_eq!(human_size(1_300_000_000), "1.3 GB");
    }

    /// The unit is chosen after the rounding, so no size reads `1000.0 KB`.
    #[test]
    fn sizes_change_unit_where_the_rounding_reaches_1000() {
        assert_eq!(human_size(1_000), "1.0 KB");
        assert_eq!(human_size(1_000_000), "1.0 MB");
        // 999.95 of a unit is the first amount that rounds to 1000.0.
        for (scale, unit, next) in [
            (1, "KB", "MB"),
            (1_000, "MB", "GB"),
            (1_000_000, "GB", "TB"),
        ] {
            assert_eq!(human_size(999_950 * scale - 1), format!("999.9 {unit}"));
            assert_eq!(human_size(999_950 * scale), format!("1.0 {next}"));
            assert_eq!(human_size(1_000_000 * scale - 1), format!("1.0 {next}"));
        }
        // TB is the last unit, so it alone may pass 1000.
        assert_eq!(human_size(u64::MAX), "18446744.1 TB");
    }

    #[test]
    fn intervals_read_in_the_largest_whole_unit() {
        assert_eq!(fmt_interval(0), "1 min");
        assert_eq!(fmt_interval(1), "1 min");
        assert_eq!(fmt_interval(59), "59 min");
        assert_eq!(fmt_interval(60), "1 h", "the shipped default");
        assert_eq!(fmt_interval(90), "1 h 30 min");
        assert_eq!(fmt_interval(120), "2 h");
        assert_eq!(fmt_interval(1440), "24 h");
        assert_eq!(fmt_interval(2880), "2 days");
        assert_eq!(fmt_interval(10_080), "7 days");
    }

    #[test]
    fn thousands_are_grouped_with_commas() {
        assert_eq!(group_thousands(0), "0");
        assert_eq!(group_thousands(999), "999");
        assert_eq!(group_thousands(1000), "1,000");
        assert_eq!(group_thousands(1_234_567), "1,234,567");
    }

    /// A typed number goes in whether or not it is punctuated: the field
    /// shows separators, and someone retyping the value will not.
    #[test]
    fn grouped_numbers_parse_with_or_without_their_separators() {
        assert_eq!(parse_grouped("52,428,800"), Some(52_428_800));
        assert_eq!(parse_grouped("52428800"), Some(52_428_800));
        assert_eq!(parse_grouped("52 428 800"), Some(52_428_800));
        assert_eq!(parse_grouped("52\u{202f}428\u{202f}800"), Some(52_428_800));
        assert_eq!(parse_grouped("52_428_800"), Some(52_428_800));
        // Separators are stripped, not validated: the field is for entering
        // a number, not for spelling one correctly.
        assert_eq!(parse_grouped("5,2,4,2,8,8,0,0"), Some(52_428_800));
        assert_eq!(parse_grouped("  1024  "), Some(1024));
        assert_eq!(parse_grouped("0"), Some(0));
    }

    /// Anything that is not a whole number leaves the field's value alone.
    #[test]
    fn a_partial_or_bogus_entry_declines() {
        // Empty is what a cleared field holds mid-edit; taking it as zero
        // would write a zero to the config between keystrokes.
        assert_eq!(parse_grouped(""), None);
        assert_eq!(parse_grouped("   "), None);
        assert_eq!(parse_grouped(","), None);
        assert_eq!(parse_grouped("1.5"), None);
        assert_eq!(parse_grouped("-1"), None);
        assert_eq!(parse_grouped("2 MB"), None);
        assert_eq!(parse_grouped("1e6"), None);
        assert_eq!(parse_grouped("٤٢"), None);
        // Past `u64::MAX`, rather than wrapping to something plausible.
        assert_eq!(parse_grouped("18,446,744,073,709,551,616"), None);
        assert_eq!(parse_grouped("+5"), None);
    }

    #[test]
    fn progress_reads_done_of_total_with_a_whole_percent() {
        assert_eq!(fmt_progress(1234, 5678, 21.7), "1,234 / 5,678 (22%)");
        assert_eq!(fmt_progress(0, 0, 100.0f32), "0 / 0 (100%)");
    }

    /// What the byte fields do every frame: render the stored number, then
    /// read back exactly it. Every default and clamp bound, plus the widest
    /// value any of those fields accepts.
    #[test]
    fn every_byte_field_value_survives_the_round_trip() {
        for n in [
            0,
            1,
            512,
            1024,
            8192,
            262_144,
            2_097_152,
            52_428_800,
            1_073_741_824,
            8_589_934_592,
            u64::MAX,
        ] {
            assert_eq!(
                parse_grouped(&group_thousands(n)),
                Some(n),
                "{} did not survive being displayed",
                n
            );
        }
    }

    #[test]
    fn rates_never_show_zero_for_nonzero() {
        assert_eq!(fmt_rate(0.0), "0 files/s");
        assert_eq!(fmt_rate(2543.0), "2543 files/s");
        // Not 3.14: clippy reads that as a botched `PI` and denies it.
        assert_eq!(fmt_rate(3.12), "3.1 files/s");
        assert_eq!(fmt_rate(0.4), "24 files/min");
        assert_eq!(fmt_rate(0.001), "1 files/min", "floor at 1/min, never 0.0");
    }

    #[test]
    fn elapsed_time_switches_to_seconds_at_one_second() {
        use std::time::Duration;
        assert_eq!(fmt_elapsed(Duration::from_millis(0)), "0 ms");
        assert_eq!(fmt_elapsed(Duration::from_millis(7)), "7 ms");
        assert_eq!(fmt_elapsed(Duration::from_millis(999)), "999 ms");
        assert_eq!(fmt_elapsed(Duration::from_millis(1000)), "1.0 s");
        assert_eq!(fmt_elapsed(Duration::from_millis(2340)), "2.3 s");
    }

    #[test]
    fn search_times_pair_up() {
        use std::time::Duration;
        let ms = Duration::from_millis;
        assert_eq!(fmt_search_times(Some(ms(12)), ms(340)), "12 ms / 340 ms");
        assert_eq!(fmt_search_times(Some(ms(5)), ms(5)), "5 ms / 5 ms");
        // Each side carries its own unit, so a pair may straddle the boundary.
        assert_eq!(fmt_search_times(Some(ms(800)), ms(1400)), "800 ms / 1.4 s");
        assert_eq!(
            fmt_search_times(Some(ms(1000)), ms(12_300)),
            "1.0 s / 12.3 s"
        );
        // Nothing matched: no first result to report.
        assert_eq!(fmt_search_times(None, ms(340)), "340 ms");
    }

    #[test]
    fn ages_read_as_minutes_then_hours_then_a_date() {
        let now = quicksearch_core::log::now_unix();
        assert_eq!(fmt_ago(now), "just now");
        assert_eq!(fmt_ago(now - 59), "just now");
        assert_eq!(fmt_ago(now - 120), "2 min ago");
        assert_eq!(fmt_ago(now - 7200), "2 h ago");
        assert!(fmt_ago(now - 200_000).contains('-'), "old = absolute date");
    }

    #[test]
    fn reconcile_summaries_omit_what_did_not_happen() {
        assert_eq!(
            fmt_reconcile_summary(0, 0),
            "Configuration change applied",
            "a pass with nothing to do still reports that it ran"
        );
        assert_eq!(
            fmt_reconcile_summary(1, 0),
            "Configuration change applied · 1 entry removed"
        );
        assert_eq!(
            fmt_reconcile_summary(1204, 0),
            "Configuration change applied · 1,204 entries removed"
        );
        assert_eq!(
            fmt_reconcile_summary(0, 7),
            "Configuration change applied · 7 entries re-examined"
        );
        assert_eq!(
            fmt_reconcile_summary(2, 3),
            "Configuration change applied · 2 entries removed · 3 entries re-examined"
        );
    }

    #[test]
    fn middle_truncation_keeps_both_ends() {
        assert_eq!(middle_truncate("short", 20), "short");
        let t = middle_truncate("/very/long/path/to/some/file.txt", 15);
        assert!(t.chars().count() <= 15);
        assert!(t.contains('…'));
        assert!(t.starts_with("/very"));
        assert!(t.ends_with("e.txt"));
    }
}
