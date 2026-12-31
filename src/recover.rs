//! Coming back after a crash. The app runs unseen for days at a time, so if
//! it ever fell over nobody would know to start it again, and windows would
//! simply stop snapping. Instead it starts itself again, quietly. If the new
//! copy falls over too within a couple of minutes, restarting is not helping
//! and it stays down until it is next opened.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// A second crash this soon after a restart is not followed by another.
pub const GIVE_UP_WITHIN_SECS: u64 = 120;

/// Holds the time of the last crash that was followed by a restart.
fn marker() -> PathBuf {
    crate::config::data_dir().join("last-crash")
}

/// Should a crash at `now` (seconds since 1970) be followed by a restart,
/// given when the last such restart was?
pub fn worth_restarting(now: u64, last: Option<u64>) -> bool {
    match last {
        // A time in the future is a clock that has been set back, not a
        // recent crash.
        Some(then) => then > now || now - then >= GIVE_UP_WITHIN_SECS,
        None => true,
    }
}

/// Forget any earlier crash. For the self-test, which crashes on purpose.
pub fn forget() {
    let _ = std::fs::remove_file(marker());
}

/// Call from the panic hook, once the panic itself has been logged, with a
/// way to start a fresh copy of the app. Returns to let the caller exit.
pub fn after_crash(start_again: impl FnOnce() -> bool) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let last = std::fs::read_to_string(marker()).ok().and_then(|s| s.trim().parse::<u64>().ok());
    if !worth_restarting(now, last) {
        crate::log!("that is the second crash within {GIVE_UP_WITHIN_SECS} seconds; staying down until next opened");
        return;
    }
    if let Some(dir) = marker().parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(marker(), now.to_string());
    if start_again() {
        crate::log!("starting again after the crash");
    } else {
        crate::log!("could not start again after the crash");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_crash_restarts_and_a_quick_second_one_does_not() {
        assert!(worth_restarting(1_000_000, None));
        // The copy that was started falls over a minute later.
        assert!(!worth_restarting(1_000_060, Some(1_000_000)));
        assert!(!worth_restarting(1_000_119, Some(1_000_000)));
        // A crash days later is a new event.
        assert!(worth_restarting(1_000_120, Some(1_000_000)));
        assert!(worth_restarting(1_400_000, Some(1_000_000)));
        // The clock was set back in between.
        assert!(worth_restarting(900_000, Some(1_000_000)));
    }
}
