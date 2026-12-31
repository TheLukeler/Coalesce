//! Update on open. Every launch asks GitHub Releases for `latest.json`; if it
//! names a newer version, the matching file is downloaded, its SHA-256 is
//! checked against the manifest, and the platform layer swaps it in and
//! restarts. All of it happens off the main thread so the app is usable at
//! once, online or not.
//!
//! The app opens at login and then runs for days, so it also looks again
//! later: soon after a check that failed (at login the network is often not
//! up yet), and a few times a day after that.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::config::{REPO, VERSION};

#[cfg(windows)]
pub const PLATFORM_KEY: &str = "windows-x64";
#[cfg(target_os = "macos")]
pub const PLATFORM_KEY: &str = "macos-universal";
#[cfg(not(any(windows, target_os = "macos")))]
pub const PLATFORM_KEY: &str = "unsupported";

pub fn manifest_url() -> String {
    format!("https://github.com/{REPO}/releases/latest/download/latest.json")
}

/// Downloads are only ever accepted from this project's own releases.
pub fn allowed_prefix() -> String {
    format!("https://github.com/{REPO}/releases/download/")
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Asset {
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub version: String,
    #[serde(default)]
    pub notes: String,
    pub assets: HashMap<String, Asset>,
}

/// "v1.2.3", "1.2.3" or "1.2" as comparable numbers.
pub fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let s = s.trim().trim_start_matches(['v', 'V']);
    let core = s.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

pub fn is_newer(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

/// The download for this platform, if the manifest describes a newer version
/// and points somewhere we trust.
pub fn pick(manifest: &Manifest, current: &str, platform: &str) -> Option<Asset> {
    if !is_newer(&manifest.version, current) {
        return None;
    }
    let asset = manifest.assets.get(platform)?;
    let hex = asset.sha256.trim();
    let well_formed = hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit());
    // GitHub treats owner and repository names case-insensitively.
    let ours = asset.url.to_ascii_lowercase().starts_with(&allowed_prefix().to_ascii_lowercase());
    (ours && well_formed).then(|| asset.clone())
}

/// A verified download waiting to be installed.
#[derive(Clone, Debug, PartialEq)]
pub struct Staged {
    pub version: String,
    pub path: PathBuf,
}

#[derive(Clone, Debug, PartialEq)]
pub enum UpdateState {
    Idle,
    Checking,
    UpToDate,
    Ready(Staged),
    Failed(String),
}

/// Shared between the checking thread and the main thread, which polls it.
#[derive(Clone)]
pub struct Updater {
    state: Arc<Mutex<UpdateState>>,
}

impl Default for Updater {
    fn default() -> Self {
        Self::new()
    }
}

impl Updater {
    pub fn new() -> Self {
        Self { state: Arc::new(Mutex::new(UpdateState::Idle)) }
    }

    pub fn state(&self) -> UpdateState {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set(&self, s: UpdateState) {
        *self.state.lock().unwrap_or_else(|e| e.into_inner()) = s;
    }

    /// Hand over a finished download exactly once.
    pub fn take_ready(&self) -> Option<Staged> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let UpdateState::Ready(staged) = &*guard {
            let staged = staged.clone();
            *guard = UpdateState::Idle;
            return Some(staged);
        }
        None
    }

    /// One line for the menu.
    pub fn status_text(&self) -> String {
        match self.state() {
            UpdateState::Idle => format!("Version {VERSION}"),
            UpdateState::Checking => format!("Version {VERSION} (checking for updates…)"),
            UpdateState::UpToDate => format!("Version {VERSION} (up to date)"),
            UpdateState::Ready(s) => {
                format!("Version {} is ready: it installs once no windows are grouped", s.version)
            }
            UpdateState::Failed(_) => format!("Version {VERSION} (update check failed)"),
        }
    }

    /// Look for an update without blocking. Does nothing if a check is
    /// already running or a download is waiting.
    #[cfg(any(windows, target_os = "macos"))]
    pub fn check_in_background(&self) {
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(*guard, UpdateState::Checking | UpdateState::Ready(_)) {
                return;
            }
            *guard = UpdateState::Checking;
        }
        let this = self.clone();
        let spawned = std::thread::Builder::new().name("update-check".into()).spawn(move || {
            let result = net::check_and_stage(VERSION);
            match &result {
                Ok(Some(s)) => crate::log!("update {} downloaded to {}", s.version, s.path.display()),
                Ok(None) => crate::log!("update check: {VERSION} is current"),
                Err(e) => crate::log!("update check failed: {e}"),
            }
            this.set(match result {
                Ok(Some(s)) => UpdateState::Ready(s),
                Ok(None) => UpdateState::UpToDate,
                Err(e) => UpdateState::Failed(e),
            });
        });
        if spawned.is_err() {
            self.set(UpdateState::Failed("could not start the update thread".into()));
        }
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    pub fn check_in_background(&self) {
        self.set(UpdateState::UpToDate);
    }
}

/// How long between routine checks while the app keeps running.
pub const CHECK_EVERY: f64 = 6.0 * 3600.0;
/// How soon to try again after a check that failed. Doubles each time it
/// fails again, up to about half an hour.
const RETRY_AFTER: f64 = 120.0;

/// Decides when to look for an update again. Times are in seconds on
/// whatever clock the caller uses.
pub struct Schedule {
    next: f64,
    failures: u32,
    /// The failure now showing has already been counted.
    counted: bool,
}

impl Schedule {
    /// For an app that has just opened and started its first check at `now`.
    pub fn started(now: f64) -> Self {
        Self { next: now + CHECK_EVERY, failures: 0, counted: false }
    }

    /// Is it time to check again? Call this now and then with the updater's
    /// state; when it says yes, start a check.
    pub fn due(&mut self, now: f64, state: &UpdateState) -> bool {
        match state {
            // Busy, or holding a download that only needs installing.
            UpdateState::Checking | UpdateState::Ready(_) => return false,
            UpdateState::Failed(_) => {
                if !self.counted {
                    self.counted = true;
                    let wait = RETRY_AFTER * f64::from(1u32 << self.failures.min(4));
                    self.failures += 1;
                    self.next = self.next.min(now + wait);
                }
            }
            UpdateState::Idle | UpdateState::UpToDate => {
                self.failures = 0;
                self.counted = false;
            }
        }
        if now < self.next {
            return false;
        }
        self.next = now + CHECK_EVERY;
        self.counted = false;
        true
    }
}

/// Run one update check right now, on this thread, as if the running app
/// were version `current`. Used by the self-tests to exercise the real
/// download path (TLS, redirects, checksum) against the real releases.
#[cfg(any(windows, target_os = "macos"))]
pub fn check_now(current: &str) -> Result<Option<Staged>, String> {
    net::check_and_stage(current)
}

/// Where downloads are kept until they are installed.
pub fn staging_dir() -> PathBuf {
    crate::config::data_dir().join("updates")
}

#[cfg(any(windows, target_os = "macos"))]
mod net {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::io::{Read, Write};
    use std::time::Duration;

    fn agent() -> ureq::Agent {
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::NativeTls)
            .root_certs(ureq::tls::RootCerts::PlatformVerifier)
            .build();
        ureq::Agent::config_builder()
            .https_only(true)
            .tls_config(tls)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_recv_response(Some(Duration::from_secs(20)))
            .timeout_global(Some(Duration::from_secs(300)))
            .user_agent(format!("Coalesce/{VERSION}"))
            .build()
            .new_agent()
    }

    /// Ask for the latest release and, if it is newer than `current`,
    /// download and verify it.
    pub fn check_and_stage(current: &str) -> Result<Option<Staged>, String> {
        let agent = agent();
        let text = agent
            .get(manifest_url())
            .call()
            .map_err(|e| format!("manifest: {e}"))?
            .body_mut()
            .read_to_string()
            .map_err(|e| format!("manifest body: {e}"))?;
        let manifest: Manifest = serde_json::from_str(&text).map_err(|e| format!("manifest json: {e}"))?;
        let Some(asset) = pick(&manifest, current, PLATFORM_KEY) else { return Ok(None) };

        let name = asset.url.rsplit('/').next().unwrap_or("update.bin");
        let safe: String = name
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
            .collect();
        let dir = staging_dir().join(manifest.version.trim_start_matches(['v', 'V']));
        std::fs::create_dir_all(&dir).map_err(|e| format!("staging dir: {e}"))?;
        let path = dir.join(if safe.is_empty() { "update.bin".to_string() } else { safe });
        let partial = path.with_extension("part");

        let response = agent.get(&asset.url).call().map_err(|e| format!("download: {e}"))?;
        let mut reader = response.into_body().into_reader();
        let mut file = std::fs::File::create(&partial).map_err(|e| format!("create: {e}"))?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 64 * 1024];
        let mut total: u64 = 0;
        loop {
            let n = reader.read(&mut buf).map_err(|e| format!("read: {e}"))?;
            if n == 0 {
                break;
            }
            total += n as u64;
            if total > 300 * 1024 * 1024 {
                let _ = std::fs::remove_file(&partial);
                return Err("download is implausibly large".into());
            }
            hasher.update(&buf[..n]);
            file.write_all(&buf[..n]).map_err(|e| format!("write: {e}"))?;
        }
        file.flush().map_err(|e| format!("flush: {e}"))?;
        drop(file);

        let digest: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
        if !digest.eq_ignore_ascii_case(asset.sha256.trim()) {
            let _ = std::fs::remove_file(&partial);
            return Err(format!("checksum mismatch: expected {}, got {digest}", asset.sha256.trim()));
        }
        let _ = std::fs::remove_file(&path);
        std::fs::rename(&partial, &path).map_err(|e| format!("rename: {e}"))?;
        Ok(Some(Staged { version: manifest.version.trim_start_matches(['v', 'V']).to_string(), path }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(version: &str, url: &str, sha: &str) -> Manifest {
        let mut assets = HashMap::new();
        assets.insert("windows-x64".to_string(), Asset { url: url.into(), sha256: sha.into(), size: 1 });
        Manifest { version: version.into(), notes: String::new(), assets }
    }

    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn versions_compare_numerically() {
        assert!(is_newer("0.10.0", "0.9.9"));
        assert!(is_newer("v1.0.0", "0.99.99"));
        assert!(is_newer("0.1.1", "0.1.0"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.1.0", "0.2.0"));
        assert!(!is_newer("garbage", "0.1.0"));
        assert_eq!(parse_version("v2.3"), Some((2, 3, 0)));
        assert_eq!(parse_version("1.2.3-beta.1"), Some((1, 2, 3)));
        assert_eq!(parse_version("1.2.3.4"), None);
    }

    #[test]
    fn only_newer_versions_from_our_own_releases_are_accepted() {
        let good = format!("{}v0.2.0/Coalesce.exe", allowed_prefix());
        assert!(pick(&manifest("0.2.0", &good, SHA), "0.1.0", "windows-x64").is_some());
        // Same or older version.
        assert!(pick(&manifest("0.1.0", &good, SHA), "0.1.0", "windows-x64").is_none());
        // Somewhere else on the internet.
        let evil = "https://example.com/Coalesce.exe";
        assert!(pick(&manifest("9.9.9", evil, SHA), "0.1.0", "windows-x64").is_none());
        let lookalike = "https://github.com/TheLukeler/Coalesce-evil/releases/download/v9/Coalesce.exe";
        assert!(pick(&manifest("9.9.9", lookalike, SHA), "0.1.0", "windows-x64").is_none());
        // The repository name's capitalisation does not matter.
        assert!(pick(&manifest("0.2.0", &good.to_lowercase(), SHA), "0.1.0", "windows-x64").is_some());
        // No file for this platform, or a checksum that is not one.
        assert!(pick(&manifest("0.2.0", &good, SHA), "0.1.0", "macos-universal").is_none());
        assert!(pick(&manifest("0.2.0", &good, "abc"), "0.1.0", "windows-x64").is_none());
    }

    #[test]
    fn manifest_parses() {
        let text = format!(
            r#"{{"version":"0.3.1","notes":"Fixes","assets":{{"macos-universal":{{"url":"{}v0.3.1/Coalesce-mac.zip","sha256":"{SHA}","size":123}}}}}}"#,
            allowed_prefix()
        );
        let m: Manifest = serde_json::from_str(&text).unwrap();
        assert_eq!(m.version, "0.3.1");
        assert_eq!(m.assets["macos-universal"].size, 123);
        assert!(pick(&m, "0.3.0", "macos-universal").is_some());
    }

    #[test]
    fn a_failed_check_is_tried_again_soon_and_then_less_often() {
        let failed = UpdateState::Failed("offline".into());
        let mut s = Schedule::started(0.0);
        // The check made on opening is still running, then fails: the
        // network was not up yet.
        assert!(!s.due(1.0, &UpdateState::Checking));
        assert!(!s.due(5.0, &failed));
        assert!(!s.due(100.0, &failed));
        // Two minutes after the failure was noticed it is time to try again.
        assert!(s.due(126.0, &failed));
        // That one fails too: the next wait is twice as long, and so on.
        assert!(!s.due(130.0, &UpdateState::Checking));
        assert!(!s.due(140.0, &failed));
        assert!(!s.due(140.0 + 239.0, &failed));
        assert!(s.due(140.0 + 241.0, &failed));
        let mut t = 400.0;
        let mut waits = Vec::new();
        for _ in 0..6 {
            assert!(!s.due(t, &failed));
            let from = t;
            while !s.due(t, &failed) {
                t += 1.0;
            }
            waits.push(t - from);
            t += 1.0;
        }
        assert_eq!(waits, vec![480.0, 960.0, 1920.0, 1920.0, 1920.0, 1920.0]);
    }

    #[test]
    fn a_running_app_looks_again_a_few_times_a_day() {
        let mut s = Schedule::started(10.0);
        assert!(!s.due(60.0, &UpdateState::UpToDate));
        assert!(!s.due(10.0 + CHECK_EVERY - 1.0, &UpdateState::UpToDate));
        assert!(s.due(10.0 + CHECK_EVERY, &UpdateState::UpToDate));
        // Having just asked, it does not ask again straight away.
        assert!(!s.due(11.0 + CHECK_EVERY, &UpdateState::Checking));
        assert!(!s.due(12.0 + CHECK_EVERY, &UpdateState::UpToDate));
        // A success after failures starts the count afresh.
        let failed = UpdateState::Failed("offline".into());
        assert!(!s.due(20.0 + CHECK_EVERY, &failed));
        assert!(s.due(20.0 + CHECK_EVERY + 120.0, &failed));
        assert!(!s.due(21.0 + CHECK_EVERY + 120.0, &UpdateState::UpToDate));
        assert!(!s.due(30.0 + CHECK_EVERY + 120.0, &failed));
        assert!(s.due(30.0 + CHECK_EVERY + 240.0, &failed));
        // A download waiting to be installed needs no further checks.
        let ready = UpdateState::Ready(Staged { version: "0.2.0".into(), path: "x".into() });
        assert!(!s.due(1.0e9, &ready));
    }

    #[test]
    fn ready_downloads_are_handed_over_once() {
        let u = Updater::new();
        assert!(u.take_ready().is_none());
        u.set(UpdateState::Ready(Staged { version: "0.2.0".into(), path: "x".into() }));
        assert!(u.status_text().contains("0.2.0"));
        assert!(u.take_ready().is_some());
        assert!(u.take_ready().is_none());
    }
}
