//! Installing, starting at sign-in, updating and uninstalling. Coalesce is a
//! single .exe that installs itself: run it from anywhere and it copies
//! itself to the user's own Programs folder (no administrator rights), adds a
//! Start menu entry and carries on from there.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use windows::core::{Interface, HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, LPARAM, WPARAM};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, IPersistFile, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegGetValueW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ,
    RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW, WM_CLOSE};

use super::tray::MAIN_CLASS;
use crate::config::{APP_NAME, VERSION};
use crate::update::Staged;

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Coalesce";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DETACHED_PROCESS: u32 = 0x0000_0008;

pub fn install_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|base| PathBuf::from(base).join("Programs").join(APP_NAME))
}

pub fn installed_exe() -> Option<PathBuf> {
    install_dir().map(|d| d.join("Coalesce.exe"))
}

fn shortcut_path() -> Option<PathBuf> {
    std::env::var_os("APPDATA")
        .map(|base| PathBuf::from(base).join(r"Microsoft\Windows\Start Menu\Programs\Coalesce.lnk"))
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy()),
    }
}

// ----------------------------------------------------------------------
// Registry
// ----------------------------------------------------------------------

fn with_key<R>(root: HKEY, path: &str, f: impl FnOnce(HKEY) -> R) -> Option<R> {
    unsafe {
        let mut key = HKEY::default();
        let status = RegCreateKeyExW(
            root,
            &HSTRING::from(path),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut key,
            None,
        );
        if status.is_err() {
            return None;
        }
        let result = f(key);
        let _ = RegCloseKey(key);
        Some(result)
    }
}

fn set_string(root: HKEY, path: &str, name: &str, value: &str) -> bool {
    let wide: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes: Vec<u8> = wide.iter().flat_map(|u| u.to_le_bytes()).collect();
    with_key(root, path, |key| unsafe {
        RegSetValueExW(key, &HSTRING::from(name), None, REG_SZ, Some(&bytes)).is_ok()
    })
    .unwrap_or(false)
}

fn set_dword(root: HKEY, path: &str, name: &str, value: u32) -> bool {
    with_key(root, path, |key| unsafe {
        RegSetValueExW(key, &HSTRING::from(name), None, REG_DWORD, Some(&value.to_le_bytes())).is_ok()
    })
    .unwrap_or(false)
}

fn delete_value(root: HKEY, path: &str, name: &str) {
    with_key(root, path, |key| unsafe {
        let _ = RegDeleteValueW(key, &HSTRING::from(name));
    });
}

fn get_string(root: HKEY, path: &str, name: &str) -> Option<String> {
    unsafe {
        let mut buf = [0u16; 512];
        let mut len = (buf.len() * 2) as u32;
        let status = RegGetValueW(
            root,
            &HSTRING::from(path),
            &HSTRING::from(name),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
            Some(&mut len),
        );
        if status.is_err() {
            return None;
        }
        let chars = (len as usize / 2).min(buf.len());
        let text = String::from_utf16_lossy(&buf[..chars]);
        Some(text.trim_end_matches('\0').to_string())
    }
}

const ADVANCED_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced";

/// One of the switches behind the desktop pages of Windows' Settings app.
pub fn advanced_setting(name: &str) -> Option<u32> {
    let mut value = 0u32;
    let mut len = 4u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(ADVANCED_KEY),
            &HSTRING::from(name),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut u32 as *mut core::ffi::c_void),
            Some(&mut len),
        )
    };
    status.is_ok().then_some(value)
}

/// Set one of those switches, or take it away again.
pub fn set_advanced_setting(name: &str, value: Option<u32>) {
    match value {
        Some(v) => {
            if !set_dword(HKEY_CURRENT_USER, ADVANCED_KEY, name, v) {
                crate::log!("could not change the Windows setting {name}");
            }
        }
        None => delete_value(HKEY_CURRENT_USER, ADVANCED_KEY, name),
    }
}

/// Windows 11 rounds its window corners; Windows 10 does not.
pub fn is_windows_11() -> bool {
    get_string(HKEY_LOCAL_MACHINE, r"SOFTWARE\Microsoft\Windows NT\CurrentVersion", "CurrentBuildNumber")
        .and_then(|s| s.trim().parse::<u32>().ok())
        .is_some_and(|build| build >= 22000)
}

// ----------------------------------------------------------------------
// Start at sign-in
// ----------------------------------------------------------------------

pub fn set_autostart(on: bool) {
    if on {
        if let Ok(exe) = std::env::current_exe() {
            let cmd = format!("\"{}\" --background", exe.display());
            if !set_string(HKEY_CURRENT_USER, RUN_KEY, APP_NAME, &cmd) {
                crate::log!("could not register start at sign-in");
            }
        }
    } else {
        delete_value(HKEY_CURRENT_USER, RUN_KEY, APP_NAME);
    }
}

pub fn autostart_enabled() -> bool {
    get_string(HKEY_CURRENT_USER, RUN_KEY, APP_NAME).is_some()
}

// ----------------------------------------------------------------------
// One copy at a time
// ----------------------------------------------------------------------

pub struct Instance(HANDLE);

impl Drop for Instance {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn try_acquire() -> Option<Instance> {
    unsafe {
        let handle = CreateMutexW(None, false, &HSTRING::from("Local\\Coalesce.SingleInstance")).ok()?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(handle);
            return None;
        }
        Some(Instance(handle))
    }
}

/// Become the one running copy. With `wait`, give a copy that is on its way
/// out (it just updated or installed us) a few seconds to finish.
pub fn acquire_single_instance(wait: bool) -> Option<Instance> {
    let tries = if wait { 50 } else { 1 };
    for i in 0..tries {
        if let Some(instance) = try_acquire() {
            return Some(instance);
        }
        if i + 1 < tries {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    None
}

/// Ask a running copy to quit and wait for it to go.
pub fn stop_running_copy() {
    unsafe {
        if let Ok(hwnd) = FindWindowW(MAIN_CLASS, PCWSTR::null()) {
            if !hwnd.is_invalid() {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }
    for _ in 0..50 {
        match try_acquire() {
            Some(_free) => return,
            None => std::thread::sleep(std::time::Duration::from_millis(100)),
        }
    }
}

// ----------------------------------------------------------------------
// Install
// ----------------------------------------------------------------------

fn create_shortcut(link_path: &Path, target: &Path) -> windows::core::Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(target))?;
        link.SetDescription(&HSTRING::from("Drag windows together and they fit themselves into a group"))?;
        if let Some(dir) = target.parent() {
            link.SetWorkingDirectory(&HSTRING::from(dir))?;
        }
        let file: IPersistFile = link.cast()?;
        file.Save(&HSTRING::from(link_path), true)?;
        Ok(())
    }
}

fn register_uninstaller(exe: &Path) {
    let exe_text = exe.display().to_string();
    let k = UNINSTALL_KEY;
    set_string(HKEY_CURRENT_USER, k, "DisplayName", APP_NAME);
    set_string(HKEY_CURRENT_USER, k, "DisplayVersion", VERSION);
    set_string(HKEY_CURRENT_USER, k, "Publisher", "Luke Stephens");
    set_string(HKEY_CURRENT_USER, k, "DisplayIcon", &exe_text);
    set_string(HKEY_CURRENT_USER, k, "UninstallString", &format!("\"{exe_text}\" --uninstall"));
    if let Some(dir) = exe.parent() {
        set_string(HKEY_CURRENT_USER, k, "InstallLocation", &dir.display().to_string());
    }
    set_dword(HKEY_CURRENT_USER, k, "NoModify", 1);
    set_dword(HKEY_CURRENT_USER, k, "NoRepair", 1);
}

pub enum Installed {
    /// We are the installed copy (or were told to run where we are).
    Here,
    /// We copied ourselves into place and started that copy; exit now.
    Handed,
}

/// Run from wherever the .exe is, without installing. For testing.
pub fn portable(args: &[String]) -> bool {
    args.iter().any(|a| a == "--portable" || a == "--self-test-crash")
        || std::env::var_os("COALESCE_PORTABLE").is_some()
}

/// Start a fresh copy of this program, as Windows would at sign-in. For when
/// the running copy is about to go down. Returns whether it was started.
pub fn start_again() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut command = Command::new(exe);
    command.args(["--background", "--restarted"]);
    if portable(&args) {
        command.arg("--portable");
    }
    command.creation_flags(DETACHED_PROCESS).spawn().is_ok()
}

/// If this .exe is not the installed one, install it and hand over.
pub fn ensure_installed(args: &[String]) -> Installed {
    if portable(args) {
        return Installed::Here;
    }
    let (Ok(current), Some(target)) = (std::env::current_exe(), installed_exe()) else {
        return Installed::Here;
    };
    if same_file(&current, &target) {
        // Keep the Start menu entry and the uninstall entry current.
        register_uninstaller(&target);
        if let Some(link) = shortcut_path() {
            if !link.exists() {
                if let Err(e) = create_shortcut(&link, &target) {
                    crate::log!("could not create the Start menu shortcut: {e}");
                }
            }
        }
        return Installed::Here;
    }
    crate::log!("installing {} to {}", current.display(), target.display());
    stop_running_copy();
    let copied = target.parent().map(std::fs::create_dir_all).and_then(|r| r.ok()).is_some()
        && replace_file(&current, &target).is_ok();
    if !copied {
        crate::log!("could not copy into place; running from {}", current.display());
        return Installed::Here;
    }
    register_uninstaller(&target);
    if let Some(link) = shortcut_path() {
        if let Err(e) = create_shortcut(&link, &target) {
            crate::log!("could not create the Start menu shortcut: {e}");
        }
    }
    match Command::new(&target).arg("--installed").creation_flags(DETACHED_PROCESS).spawn() {
        Ok(_) => Installed::Handed,
        Err(e) => {
            crate::log!("installed, but could not start the installed copy: {e}");
            Installed::Here
        }
    }
}

/// Put `source` at `target`, moving a running `target` out of the way first.
/// Windows lets a running program be renamed, but not overwritten.
fn replace_file(source: &Path, target: &Path) -> std::io::Result<()> {
    let old = target.with_extension("old.exe");
    let _ = std::fs::remove_file(&old);
    if target.exists() {
        std::fs::rename(target, &old)?;
    }
    match std::fs::copy(source, target) {
        Ok(_) => Ok(()),
        Err(e) => {
            // Put the previous one back rather than leave nothing.
            let _ = std::fs::rename(&old, target);
            Err(e)
        }
    }
}

/// Remove what a previous update left behind.
pub fn cleanup() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::fs::remove_file(exe.with_extension("old.exe"));
    }
    let _ = std::fs::remove_dir_all(crate::update::staging_dir());
}

// ----------------------------------------------------------------------
// Update
// ----------------------------------------------------------------------

/// Swap in a downloaded version and start it. The caller then exits.
pub fn apply_update(staged: &Staged) -> std::io::Result<()> {
    let current = std::env::current_exe()?;
    replace_file(&staged.path, &current)?;
    if installed_exe().is_some_and(|i| same_file(&i, &current)) {
        // Keep the version shown in Windows' list of installed apps current.
        register_uninstaller(&current);
    }
    Command::new(&current)
        .args(["--updated", &staged.version])
        .creation_flags(DETACHED_PROCESS)
        .spawn()?;
    Ok(())
}

// ----------------------------------------------------------------------
// Uninstall
// ----------------------------------------------------------------------

pub fn uninstall() {
    stop_running_copy();
    // A copy that was not running, or was cut off, may have left this to us.
    if let Some(before) = crate::config::Settings::load().snap_before {
        super::snap::resume(&before);
    }
    set_autostart(false);
    unsafe {
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(UNINSTALL_KEY));
    }
    if let Some(link) = shortcut_path() {
        let _ = std::fs::remove_file(link);
    }
    let _ = std::fs::remove_dir_all(crate::config::data_dir());
    // A running program cannot delete its own folder, so leave that to a
    // command that waits a moment for us to exit.
    if let Some(dir) = install_dir() {
        let script = format!("ping -n 3 127.0.0.1 >nul & rmdir /s /q \"{}\"", dir.display());
        let _ = Command::new("cmd").args(["/c", &script]).creation_flags(CREATE_NO_WINDOW).spawn();
    }
}
