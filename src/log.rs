//! The run log: one line for each build that ran.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::sys::Exit;

/// The log moves to `<name>.1` at this size, so two files are the most.
const FULL: u64 = 4 << 20;

pub fn append(
    path: &Path,
    waited: Duration,
    ran: Duration,
    exit: Exit,
    key: Option<&str>,
    command: &str,
) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if std::fs::metadata(path).is_ok_and(|m| m.len() > FULL) {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        std::fs::rename(path, old)?;
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let key = key.unwrap_or("-").replace(char::is_control, " ");
    let dir = std::env::current_dir().map(|d| d.to_string_lossy().replace(char::is_control, " "));
    let line = format!(
        "{}\twait={:.1}\trun={:.1}\texit={}\tkey={key}\tdir={}\t{command}\n",
        utc(now),
        waited.as_secs_f64(),
        ran.as_secs_f64(),
        exit.code(),
        dir.unwrap_or_default(),
    );
    // One write in append mode: lines of two builds do not mix.
    OpenOptions::new().append(true).create(true).mode(0o600).open(path)?.write_all(line.as_bytes())
}

/// Seconds since 1970 as a date (method: H. Hinnant, "chrono-compatible
/// low-level date algorithms").
fn utc(secs: u64) -> String {
    let (days, s) = (secs / 86_400, secs % 86_400);
    let z = days + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", s / 3600, s / 60 % 60, s % 60)
}

#[cfg(test)]
mod tests {
    #[test]
    fn dates() {
        assert_eq!(super::utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(super::utc(951_782_399), "2000-02-28T23:59:59Z");
        assert_eq!(super::utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(super::utc(1_767_225_599), "2025-12-31T23:59:59Z");
    }
}
