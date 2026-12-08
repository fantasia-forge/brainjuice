use anyhow::{Context, Result};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

pub fn home_dir() -> Result<PathBuf> {
    std::env::var("HOME")
        .map(PathBuf::from)
        .context("HOME environment variable not set")
}

/// Formats an ISO 8601 timestamp as `YYYY-MM-DD HH:MM UTC`.
pub fn format_iso_utc(timestamp: &str) -> String {
    if let Some((date, rest)) = timestamp.split_once('T')
        && rest.len() >= 5
    {
        return format!("{date} {} UTC", &rest[..5]);
    }
    timestamp.to_string()
}

/// Formats an ISO 8601 timestamp as `MM-DDTHH:MMZ` for compact output.
pub fn format_reset_compact(timestamp: &str) -> String {
    if let Some((date, rest)) = timestamp.split_once('T')
        && date.len() >= 10
        && rest.len() >= 5
    {
        return format!("{}T{}Z", &date[5..], &rest[..5]);
    }
    timestamp.to_string()
}

/// Formats an ISO 8601 timestamp as `MM-DD` for date-level resets.
pub fn format_reset_date(timestamp: &str) -> String {
    if let Some((date, _)) = timestamp.split_once('T')
        && date.len() >= 10
    {
        return date[5..].to_string();
    }
    timestamp.to_string()
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = month as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + (day as i64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Parses an ISO 8601 UTC timestamp (`YYYY-MM-DDTHH:MM:SS[.fff]Z`) into Unix epoch seconds.
pub fn parse_iso8601_utc_secs(ts: &str) -> Option<i64> {
    let (date, time_raw) = ts.trim().split_once('T')?;
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: u32 = date_parts.next()?.parse().ok()?;
    let day: u32 = date_parts.next()?.parse().ok()?;
    if date_parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }

    let time_no_tz = time_raw
        .strip_suffix('Z')
        .or_else(|| time_raw.strip_suffix("+00:00"))?;
    let hms = time_no_tz.split('.').next()?;
    let mut hms_parts = hms.split(':');
    let hour: i64 = hms_parts.next()?.parse().ok()?;
    let minute: i64 = hms_parts.next()?.parse().ok()?;
    let second: i64 = hms_parts.next()?.parse().ok()?;
    if hms_parts.next().is_some()
        || !(0..24).contains(&hour)
        || !(0..60).contains(&minute)
        || !(0..60).contains(&second)
    {
        return None;
    }

    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3_600 + minute * 60 + second)
}

pub fn atomic_write(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }

    let file_name = path
        .file_name()
        .context("invalid file path without file name")?
        .to_string_lossy();
    let tmp_path = path.with_file_name(format!("{file_name}.tmp"));

    let mut file = File::create(&tmp_path)
        .with_context(|| format!("failed to create temporary file {}", tmp_path.display()))?;

    // On Unix, if target file already exists, inherit its permissions
    #[cfg(unix)]
    if let Ok(metadata) = fs::metadata(path) {
        let perms = metadata.permissions();
        let _ = file.set_permissions(perms);
    }

    file.write_all(content.as_bytes())
        .with_context(|| format!("failed to write to temporary file {}", tmp_path.display()))?;
    file.sync_all()
        .with_context(|| format!("failed to sync temporary file {}", tmp_path.display()))?;
    drop(file);

    fs::rename(&tmp_path, path).with_context(|| {
        format!(
            "failed to replace {} with {}",
            path.display(),
            tmp_path.display()
        )
    })?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_dir(name: &str) -> PathBuf {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("brainjuice_test_{name}_{timestamp}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn formats_compact_reset_timestamps() {
        assert_eq!(
            format_reset_compact("2026-12-15T18:03:10.000Z"),
            "12-15T18:03Z"
        );
        assert_eq!(format_reset_compact("not-a-timestamp"), "not-a-timestamp");
    }

    #[test]
    fn formats_date_only_reset_timestamps() {
        assert_eq!(format_reset_date("2026-11-30T12:07:49.000Z"), "11-30");
        assert_eq!(format_reset_date("not-a-timestamp"), "not-a-timestamp");
    }

    #[test]
    fn parses_iso8601_utc_timestamps() {
        assert_eq!(parse_iso8601_utc_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_iso8601_utc_secs("2024-02-29T12:30:45Z"),
            Some(1_709_209_845)
        );
        assert_eq!(
            parse_iso8601_utc_secs("2026-12-14T13:47:19.123Z"),
            Some(1_797_256_039)
        );
        assert_eq!(parse_iso8601_utc_secs("not-a-timestamp"), None);
    }

    #[test]
    fn test_atomic_write_creates_and_overwrites() {
        let dir = test_dir("atomic_write");
        let target = dir.join("sub").join("test.txt");

        atomic_write(&target, "first content\n").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "first content\n");

        atomic_write(&target, "second content\n").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "second content\n");

        assert!(!target.with_file_name("test.txt.tmp").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
