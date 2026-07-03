//! Extremely simple usage metrics: one tab-separated line per memory
//! operation, appended to usage.log in the store directory. Answers "is
//! this actually getting used" with tail and grep; delete the file anytime.
//! Best-effort by design — metrics must never break the operation they
//! measure, so all errors are swallowed.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

use crate::store;

const MAX_DETAIL_CHARS: usize = 200;

pub fn log(dir: &Path, op: &str, detail: &str) {
    let detail: String = detail
        .replace(['\n', '\t'], " ")
        .chars()
        .take(MAX_DETAIL_CHARS)
        .collect();
    let line = format!("{}\t{op}\t{detail}\n", iso_utc(store::now()));
    if let Ok(file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("usage.log"))
    {
        let _ = (&file).write(line.as_bytes());
    }
}

/// Unix seconds → "YYYY-MM-DDTHH:MM:SSZ", no chrono dependency.
fn iso_utc(ts: i64) -> String {
    let days = ts.div_euclid(86_400);
    let secs = ts.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

/// Days since 1970-01-01 → (year, month, day). Howard Hinnant's
/// civil_from_days algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_utc_formats_correctly() {
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_utc(86_399), "1970-01-01T23:59:59Z");
        assert_eq!(iso_utc(1_751_500_800), "2025-07-03T00:00:00Z");
        // Leap year day.
        assert_eq!(iso_utc(1_709_164_800), "2024-02-29T00:00:00Z");
    }
}
