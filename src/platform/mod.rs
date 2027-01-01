//! Everything that talks to the operating system lives under here.

#[cfg(windows)]
pub mod windows;

#[cfg(target_os = "macos")]
pub mod macos;

use std::time::Instant;

/// Seconds since the app started, the clock the engine runs on.
pub struct Clock(Instant);

impl Default for Clock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock {
    pub fn new() -> Self {
        Self(Instant::now())
    }

    pub fn now(&self) -> f64 {
        self.0.elapsed().as_secs_f64()
    }
}

/// The short guide shown from the menu on both platforms.
pub fn help_text(detach_key: &str, bypass_key: &str) -> String {
    format!(
        "Drag a window up against another one and let go: it snaps on and resizes to fit.\n\n\
         • Drop a window above or below one that is already in a group to split that spot in two.\n\
         • Drag the seam between two grouped windows and both resize together.\n\
         • Click the seam to break them apart.\n\
         • Hold a window over the title bar of another, full screen or not, until the glass pours \
           down, and let go: they share the space side by side.\n\
         • Drag any window in a group to move the whole group.\n\
         • Hold {detach_key} and drag a window to pull it out of its group. A short tug springs \
           back; pull further and it tears free.\n\
         • Hold {bypass_key} while dragging to place a window without snapping.\n\
         • Minimize one window in a group and the rest go with it."
    )
}
