//! Opening at login, updating in place, and making sure only one copy runs.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config::BUNDLE_ID;
use crate::update::Staged;

/// `/Applications/Coalesce.app` when the program inside it is running.
pub fn bundle_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    // Coalesce.app/Contents/MacOS/Coalesce
    let bundle = exe.parent()?.parent()?.parent()?;
    (bundle.extension().and_then(|e| e.to_str()) == Some("app")).then(|| bundle.to_path_buf())
}

/// macOS runs freshly downloaded apps from a hidden read-only copy until they
/// are moved; nothing can be updated from there.
pub fn is_translocated(path: &Path) -> bool {
    path.to_string_lossy().contains("/AppTranslocation/")
}

// ----------------------------------------------------------------------
// Open at login
// ----------------------------------------------------------------------

fn agent_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/LaunchAgents").join(format!("{BUNDLE_ID}.plist")))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// What macOS is asked to run at login. It is the app's own program rather
/// than `/usr/bin/open`, so that where macOS lists the things that open at
/// login (and in the notice it shows when one is added) the item is called
/// Coalesce, not "open". `--background` tells the app that nobody asked for
/// it just now, so it must not put anything on screen.
fn agent_plist(bundle: &Path) -> String {
    let program = bundle.join("Contents/MacOS/Coalesce");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{BUNDLE_ID}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
        <string>--background</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
    <key>AssociatedBundleIdentifiers</key>
    <array>
        <string>{BUNDLE_ID}</string>
    </array>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#,
        xml_escape(&program.to_string_lossy())
    )
}

/// Turn opening at login on or off. It is a small file in the user's own
/// LaunchAgents folder that asks macOS to open the app when they log in.
pub fn set_login_item(on: bool) -> bool {
    let Some(path) = agent_path() else { return false };
    if !on {
        return std::fs::remove_file(&path).is_ok() || !path.exists();
    }
    let Some(bundle) = bundle_path() else {
        crate::log!("not running from an app bundle; cannot open at login");
        return false;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let text = agent_plist(&bundle);
    // Already as it should be: leave the file alone, so that macOS does not
    // take it for a new item every time the app opens.
    if std::fs::read_to_string(&path).is_ok_and(|have| have == text) {
        return true;
    }
    match std::fs::write(&path, text) {
        Ok(()) => true,
        Err(e) => {
            crate::log!("could not write {}: {e}", path.display());
            false
        }
    }
}

pub fn login_item_enabled() -> bool {
    agent_path().is_some_and(|p| p.exists())
}

/// If the app has been moved since opening at login was switched on, point
/// the login item at where it lives now. Not from a temporary location,
/// which will not be there next time.
pub fn refresh_login_item() {
    if login_item_enabled() && bundle_path().is_some_and(|b| !is_translocated(&b)) {
        set_login_item(true);
    }
}

/// Start a fresh copy of the app, without bringing anything forward. For
/// when the running copy is about to go down. Returns whether it started.
pub fn start_again() -> bool {
    match bundle_path() {
        Some(bundle) => Command::new("/usr/bin/open")
            .args(["-n", "-g"])
            .arg(&bundle)
            .args(["--args", "--background", "--restarted"])
            .spawn()
            .is_ok(),
        None => std::env::current_exe()
            .ok()
            .is_some_and(|exe| Command::new(exe).args(["--background", "--restarted"]).spawn().is_ok()),
    }
}

// ----------------------------------------------------------------------
// One copy at a time
// ----------------------------------------------------------------------

/// Held for as long as the app runs.
pub struct Instance(#[allow(dead_code)] File);

pub fn single_instance(wait: bool) -> Option<Instance> {
    let dir = crate::config::data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let file = File::options().create(true).truncate(false).write(true).open(dir.join("lock")).ok()?;
    let tries = if wait { 60 } else { 1 };
    for i in 0..tries {
        if file.try_lock().is_ok() {
            return Some(Instance(file));
        }
        if i + 1 < tries {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    None
}

/// Remove what a previous update left behind.
pub fn cleanup() {
    let _ = std::fs::remove_dir_all(crate::update::staging_dir());
    if let Some(bundle) = bundle_path() {
        if let Some(parent) = bundle.parent() {
            let _ = std::fs::remove_dir_all(parent.join(".Coalesce-previous.app"));
        }
    }
}

// ----------------------------------------------------------------------
// Update
// ----------------------------------------------------------------------

fn run(program: &str, args: &[&std::ffi::OsStr]) -> Result<String, String> {
    let out = Command::new(program).args(args).output().map_err(|e| format!("{program}: {e}"))?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if out.status.success() {
        Ok(text)
    } else {
        Err(format!("{program} failed: {}", text.trim()))
    }
}

/// The identity macOS ties permissions to. If it changes between versions
/// the user has to grant Accessibility again, so it is worth noticing.
fn requirement(app: &Path) -> Option<String> {
    let text = run("/usr/bin/codesign", &["-d".as_ref(), "-r-".as_ref(), app.as_os_str()]).ok()?;
    text.lines().find(|l| l.contains("designated =>")).map(|l| l.trim().to_string())
}

/// Unpack a downloaded version over the running app and open it. The caller
/// then quits.
pub fn apply_update(staged: &Staged) -> Result<(), String> {
    let bundle = bundle_path().ok_or("not running from an app bundle")?;
    if is_translocated(&bundle) {
        return Err("the app is running from a temporary location; move it to Applications first".into());
    }
    let parent = bundle.parent().ok_or("app bundle has no parent folder")?;

    let unpacked = crate::update::staging_dir().join("unpacked");
    let _ = std::fs::remove_dir_all(&unpacked);
    std::fs::create_dir_all(&unpacked).map_err(|e| format!("create {}: {e}", unpacked.display()))?;
    run("/usr/bin/ditto", &["-x".as_ref(), "-k".as_ref(), staged.path.as_os_str(), unpacked.as_os_str()])?;

    let fresh = unpacked.join("Coalesce.app");
    if !fresh.join("Contents/MacOS/Coalesce").is_file() {
        return Err("the download does not contain Coalesce.app".into());
    }
    // The seal must be intact: nothing added, removed or altered.
    run("/usr/bin/codesign", &["--verify".as_ref(), "--deep".as_ref(), "--strict".as_ref(), fresh.as_os_str()])?;
    let (old, new) = (requirement(&bundle), requirement(&fresh));
    if old.is_some() && old != new {
        crate::log!("signing identity changed ({old:?} -> {new:?}); Accessibility may need granting again");
    }

    // Swap: move the running app aside, move the new one in. A running
    // program keeps working from wherever its files are moved to.
    let previous = parent.join(".Coalesce-previous.app");
    let _ = std::fs::remove_dir_all(&previous);
    std::fs::rename(&bundle, &previous).map_err(|e| format!("move the current app aside: {e}"))?;
    if let Err(first) = std::fs::rename(&fresh, &bundle) {
        // Different disk: copy instead.
        let copied = run("/usr/bin/ditto", &[fresh.as_os_str(), bundle.as_os_str()]);
        if let Err(second) = copied {
            let _ = std::fs::remove_dir_all(&bundle);
            let _ = std::fs::rename(&previous, &bundle);
            return Err(format!("install the new app: {first}; {second}"));
        }
    }

    Command::new("/usr/bin/open")
        .arg("-n")
        .arg(&bundle)
        .args(["--args", "--updated", &staged.version])
        .spawn()
        .map_err(|e| format!("open the new version: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_item_points_at_the_bundle_and_escapes_it() {
        let text = agent_plist(Path::new("/Applications/Tools & Toys/Coalesce.app"));
        // The app's own program, so macOS lists the item under its name.
        assert!(text.contains("<string>/Applications/Tools &amp; Toys/Coalesce.app/Contents/MacOS/Coalesce</string>"));
        assert!(text.contains("<string>--background</string>"));
        assert!(!text.contains("/usr/bin/open"));
        assert!(text.contains("<string>com.thelukeler.coalesce</string>"));
        assert!(text.contains("<key>RunAtLoad</key>"));
    }
}
