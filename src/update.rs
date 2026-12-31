//! Update on open. Every launch asks GitHub Releases for `latest.json`; if it
//! names a newer version, the matching file is downloaded, its SHA-256 is
//! checked against the manifest, and the platform layer swaps it in and
//! restarts. All of it happens off the main thread so the app is usable at
//! once, online or not.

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
            UpdateState::Ready(s) => format!("Installing version {}…", s.version),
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
    fn ready_downloads_are_handed_over_once() {
        let u = Updater::new();
        assert!(u.take_ready().is_none());
        u.set(UpdateState::Ready(Staged { version: "0.2.0".into(), path: "x".into() }));
        assert!(u.status_text().contains("0.2.0"));
        assert!(u.take_ready().is_some());
        assert!(u.take_ready().is_none());
    }
}
