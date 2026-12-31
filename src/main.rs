// No console window on Windows; this is a background app.
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() {
    #[cfg(windows)]
    std::process::exit(coalesce::platform::windows::run());

    #[cfg(target_os = "macos")]
    std::process::exit(coalesce::platform::macos::run());

    #[cfg(not(any(windows, target_os = "macos")))]
    {
        eprintln!("Coalesce runs on Windows and macOS. On this system only the tests and the simulator are available.");
        std::process::exit(1);
    }
}
