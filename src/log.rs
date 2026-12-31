//! A tiny file logger. There is no way to attach a debugger to someone else's
//! desktop, so when something misbehaves the log is how we find out why.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// The open file and how big it has grown.
static LOG: Mutex<Option<(File, u64)>> = Mutex::new(None);
/// Past this the log is put aside as `coalesce.old.log` and a new one begun.
/// The app runs for weeks at a time, so this is checked as it writes and not
/// only when it opens.
const MAX_BYTES: u64 = 512 * 1024;

pub fn path() -> PathBuf {
    crate::config::data_dir().join("coalesce.log")
}

fn open() -> Option<(File, u64)> {
    let path = path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if std::fs::metadata(&path).map(|m| m.len() > MAX_BYTES).unwrap_or(false) {
        let _ = std::fs::rename(&path, path.with_extension("old.log"));
    }
    let file = OpenOptions::new().create(true).append(true).open(&path).ok()?;
    let size = file.metadata().map(|m| m.len()).unwrap_or(0);
    Some((file, size))
}

/// Open the log, starting a fresh file once the old one has grown large.
pub fn init() {
    *LOG.lock().unwrap_or_else(|e| e.into_inner()) = open();
}

/// Days since 1 January 1970 as a year, month and day.
fn date(days: i64) -> (i64, i64, i64) {
    // Howard Hinnant's days-to-civil algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 { shifted_month + 3 } else { shifted_month - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// "2026-12-31 23:51:00 UTC" for a number of seconds since 1970.
fn stamp(secs: u64) -> String {
    let (h, m, s) = ((secs / 3600) % 24, (secs / 60) % 60, secs % 60);
    let (year, month, day) = date((secs / 86_400) as i64);
    format!("{year:04}-{month:02}-{day:02} {h:02}:{m:02}:{s:02} UTC")
}

pub fn write(line: std::fmt::Arguments) {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let text = format!("[{}] {line}\n", stamp(secs));
    if cfg!(debug_assertions) {
        eprint!("{text}");
    }
    let mut guard = LOG.lock().unwrap_or_else(|e| e.into_inner());
    if guard.as_ref().is_some_and(|(_, size)| *size > MAX_BYTES) {
        // Close it before putting it aside; Windows will not rename an open file.
        *guard = None;
        *guard = open();
    }
    if let Some((file, size)) = guard.as_mut() {
        if file.write_all(text.as_bytes()).is_ok() {
            *size += text.len() as u64;
        }
    }
}

#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {
        $crate::log::write(format_args!($($arg)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_written_as_dates() {
        assert_eq!(stamp(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(stamp(951_782_400), "2000-02-29 00:00:00 UTC");
        assert_eq!(stamp(951_868_799), "2000-02-29 23:59:59 UTC");
        assert_eq!(stamp(951_868_800), "2000-03-01 00:00:00 UTC");
        assert_eq!(stamp(1_798_761_060), "2026-12-31 23:51:00 UTC");
        assert_eq!(stamp(1_798_761_600), "2027-01-01 00:00:00 UTC");
        assert_eq!(stamp(4_102_444_800), "2100-01-01 00:00:00 UTC");
        assert_eq!(date(-1), (1969, 12, 31));
    }
}
