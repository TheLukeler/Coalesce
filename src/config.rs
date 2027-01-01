//! Settings, kept as a small JSON file the user never has to look at.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::engine::EngineConfig;

pub const APP_NAME: &str = "Coalesce";
pub const BUNDLE_ID: &str = "com.thelukeler.coalesce";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const REPO: &str = "TheLukeler/Coalesce";

/// The parts of Windows' Snap that Coalesce takes over, as the user had them.
/// No number means the setting was not there, which Windows takes as on.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapBefore {
    /// Windows dragged to an edge or a corner are tiled or maximized.
    pub docking: bool,
    /// Layouts over the maximize button.
    pub flyout: Option<u32>,
    /// Layouts at the top of the screen.
    pub bar: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Master switch for snapping.
    pub enabled: bool,
    /// The liquid glass: outlines that reach for each other, bridges, frames.
    pub glow: bool,
    /// Keep a frame of glass standing round every group.
    pub frame: bool,
    /// Glide windows into place rather than jumping.
    pub animate: bool,
    /// Minimizing one window of a group minimizes all of it.
    pub group_minimize: bool,
    /// Clicking one window of a group brings all of it forward.
    pub group_raise: bool,
    /// Space between grouped windows.
    pub gap: f64,
    /// How close two edges must come to snap.
    pub snap_distance: f64,
    /// None until the first run, which switches it on without asking. After
    /// that it records what the switch in the menu was last set to.
    pub launch_at_login: Option<bool>,
    /// Windows only: stand in for the system's own Snap while running.
    pub replace_snap: bool,
    /// Windows only: how Snap was set before we switched it off, for as long
    /// as it is ours to put back.
    pub snap_before: Option<SnapBefore>,
    /// Check for a new version every time the app opens.
    pub auto_update: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            glow: true,
            frame: true,
            animate: true,
            group_minimize: true,
            group_raise: true,
            gap: 12.0,
            snap_distance: 40.0,
            launch_at_login: None,
            replace_snap: true,
            snap_before: None,
            auto_update: true,
        }
    }
}

impl Settings {
    pub fn path() -> PathBuf {
        data_dir().join("settings.json")
    }

    pub fn load() -> Self {
        std::fs::read_to_string(Self::path())
            .ok()
            .and_then(|s| serde_json::from_str::<Settings>(&s).ok())
            .map(Settings::sanitized)
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let path = Self::path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        match serde_json::to_string_pretty(self) {
            Ok(text) => {
                if let Err(e) = std::fs::write(&path, text) {
                    crate::log!("could not save settings: {e}");
                }
            }
            Err(e) => crate::log!("could not encode settings: {e}"),
        }
    }

    /// Keep hand-edited values inside a range that still works.
    pub fn sanitized(mut self) -> Self {
        let d = Settings::default();
        self.gap = if self.gap.is_finite() { self.gap.clamp(0.0, 40.0) } else { d.gap };
        self.snap_distance = if self.snap_distance.is_finite() {
            self.snap_distance.clamp(8.0, 120.0)
        } else {
            d.snap_distance
        };
        self
    }

    /// `corner_radius` is how round this system draws its window corners.
    /// `follow_speed` is how fast a group can be dragged on this system
    /// before its frame is better faded than shown trailing behind.
    pub fn engine_config(&self, corner_radius: f64, follow_speed: f64) -> EngineConfig {
        EngineConfig {
            enabled: self.enabled,
            gap: self.gap,
            snap_distance: self.snap_distance,
            animate: self.animate,
            glow: self.glow,
            frame: self.frame,
            group_minimize: self.group_minimize,
            group_raise: self.group_raise,
            corner_radius,
            follow_speed,
            ..EngineConfig::default()
        }
    }
}

/// Where settings, the log and downloaded updates live.
pub fn data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(base) = std::env::var_os("APPDATA") {
            return PathBuf::from(base).join(APP_NAME);
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join("Library/Application Support").join(APP_NAME);
        }
    }
    std::env::temp_dir().join(APP_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_and_missing_fields_fall_back_to_defaults() {
        let s: Settings = serde_json::from_str(r#"{"glow": false, "something_new": 3}"#).unwrap();
        assert!(!s.glow);
        assert!(s.enabled && s.frame);
        assert_eq!(s.gap, 12.0);
        assert_eq!(s.launch_at_login, None);
    }

    #[test]
    fn silly_values_are_reined_in() {
        let s: Settings = serde_json::from_str(r#"{"gap": 900, "snap_distance": -4}"#).unwrap();
        let s = s.sanitized();
        assert_eq!(s.gap, 40.0);
        assert_eq!(s.snap_distance, 8.0);
    }

    #[test]
    fn settings_round_trip() {
        let mut s = Settings::default();
        s.launch_at_login = Some(true);
        s.animate = false;
        let text = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<Settings>(&text).unwrap(), s);
    }
}
