//! Timestamped single-line logging for `daemon.log` (via stderr).
//!
//! Format (`<ISO8601-UTC> <LEVEL> <scope>: <msg>`) aligns with Sumus desktop's
//! file log so both share one timeline and level markers.

use std::time::{SystemTime, UNIX_EPOCH};

const MAX_MSG_CHARS: usize = 2_000;

pub(crate) fn utc_iso(time: SystemTime) -> String {
    let dur = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = dur.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z", rem / 3_600, (rem % 3_600) / 60, rem % 60, dur.subsec_millis())
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn sanitize_inline(msg: &str, max_chars: usize) -> String {
    let clean: String = msg.split_whitespace().collect::<Vec<_>>().join(" ").chars().filter(|c| !c.is_control()).collect();
    if clean.chars().count() <= max_chars {
        clean
    } else {
        format!("{} …[cut]", clean.chars().take(max_chars).collect::<String>())
    }
}

pub(crate) fn format_line(time: SystemTime, level: &str, scope: &str, msg: &str) -> String {
    format!("{} {:<5} {scope}: {}", utc_iso(time), level, sanitize_inline(msg, MAX_MSG_CHARS))
}

pub(crate) fn info(scope: &str, msg: impl AsRef<str>) {
    eprintln!("{}", format_line(SystemTime::now(), "INFO", scope, msg.as_ref()));
}

pub(crate) fn warn(scope: &str, msg: impl AsRef<str>) {
    eprintln!("{}", format_line(SystemTime::now(), "WARN", scope, msg.as_ref()));
}

pub(crate) fn error(scope: &str, msg: impl AsRef<str>) {
    eprintln!("{}", format_line(SystemTime::now(), "ERROR", scope, msg.as_ref()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn formats_timestamp_level_and_clips_multiline() {
        assert_eq!(utc_iso(UNIX_EPOCH + Duration::from_millis(1_796_981_824_123)), "2026-12-11T09:37:04.123Z");
        assert_eq!(sanitize_inline("a\n  b\t\x07c", 10), "a b c");
        assert_eq!(sanitize_inline("abcdef", 4), "abcd …[cut]");
        assert_eq!(format_line(UNIX_EPOCH, "WARN", "agents", "failed\nnow"), "1970-01-01T00:00:00.000Z WARN  agents: failed now");
    }
}
