//! Windows' own Snap: tiling a window dragged to an edge or a corner, and the
//! layouts offered over the maximize button and at the top of the screen.
//! Coalesce stands in for those while it runs and gives them back when it
//! goes.
//!
//! Snap's master switch (`SPI_SETWINARRANGING`) is deliberately left alone:
//! with it off, a maximized window no longer comes loose when it is dragged
//! by its title bar, which is how two full-size windows are merged.

use windows::core::BOOL;
use windows::Win32::UI::WindowsAndMessaging::{
    SystemParametersInfoW, SPIF_SENDCHANGE, SPI_GETDOCKMOVING, SPI_GETWINARRANGING, SPI_SETDOCKMOVING,
    SYSTEM_PARAMETERS_INFO_ACTION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
};

use super::install::{advanced_setting, set_advanced_setting};
use crate::config::SnapBefore;

/// Windows 11: the layouts over the maximize button, and the bar of them
/// that comes down when a window is dragged to the top of the screen.
const FLYOUT: &str = "EnableSnapAssistFlyout";
const BAR: &str = "EnableSnapBar";

fn get(action: SYSTEM_PARAMETERS_INFO_ACTION) -> bool {
    let mut on = BOOL(0);
    let none = SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0);
    let out = Some(&mut on as *mut BOOL as *mut core::ffi::c_void);
    unsafe { SystemParametersInfoW(action, 0, out, none) }.is_ok() && on.as_bool()
}

/// Does Windows tile or maximize a window dragged to the edge of the screen?
pub fn docks() -> bool {
    get(SPI_GETWINARRANGING) && get(SPI_GETDOCKMOVING)
}

fn set_docking(on: bool) {
    // For this sign-in only: nothing is written to the user's settings.
    // The documentation puts the value in the pointer; Windows reads the
    // number. Give both.
    let value = Some(on as usize as *mut core::ffi::c_void);
    if let Err(e) = unsafe { SystemParametersInfoW(SPI_SETDOCKMOVING, on as u32, value, SPIF_SENDCHANGE) } {
        crate::log!("could not switch docking at the screen edges {}: {e}", if on { "on" } else { "off" });
    }
}

pub fn current() -> SnapBefore {
    SnapBefore { docking: get(SPI_GETDOCKMOVING), flyout: advanced_setting(FLYOUT), bar: advanced_setting(BAR) }
}

/// Step into Snap's place.
pub fn pause() {
    for name in [FLYOUT, BAR] {
        if advanced_setting(name) != Some(0) {
            set_advanced_setting(name, Some(0));
        }
    }
    if get(SPI_GETDOCKMOVING) {
        set_docking(false);
    }
}

/// Put everything back as it was.
pub fn resume(before: &SnapBefore) {
    set_advanced_setting(FLYOUT, before.flyout);
    set_advanced_setting(BAR, before.bar);
    if before.docking {
        set_docking(true);
    }
}
