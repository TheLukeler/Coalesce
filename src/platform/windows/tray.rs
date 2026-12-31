//! The notification-area icon and its menu.

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, DestroyIcon, DestroyMenu, GetCursorPos,
    GetSystemMetrics, PostMessageW, SetForegroundWindow, TrackPopupMenu, HICON, ICONINFO, MF_CHECKED,
    MF_GRAYED, MF_SEPARATOR, MF_STRING, SM_CXSMICON, TPM_BOTTOMALIGN, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, WM_APP, WM_NULL,
};

/// Message the tray icon sends to the main window.
pub const WM_TRAY: u32 = WM_APP + 1;
const TRAY_ID: u32 = 1;

pub enum Item {
    Label(String),
    Check { id: u32, text: &'static str, checked: bool },
    Action { id: u32, text: &'static str },
    Separator,
}

pub struct Tray {
    hwnd: HWND,
    icon: HICON,
    added: bool,
}

fn copy_into(dst: &mut [u16], text: &str) {
    let wide: Vec<u16> = text.encode_utf16().collect();
    let n = wide.len().min(dst.len().saturating_sub(1));
    dst[..n].copy_from_slice(&wide[..n]);
    dst[n] = 0;
}

/// Build the tray icon from the mark drawn in `icon.rs`.
fn make_icon() -> HICON {
    unsafe {
        let size = (GetSystemMetrics(SM_CXSMICON).max(16) * 2) as usize;
        let rgba = crate::icon::glyph(size, [255, 176, 92]);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size as i32,
                biHeight: -(size as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(color) = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
            return HICON::default();
        };
        if bits.is_null() {
            let _ = DeleteObject(color.into());
            return HICON::default();
        }
        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, size * size * 4);
        for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(rgba.as_chunks::<4>().0) {
            // Straight RGBA in, premultiplied BGRA out.
            let a = s[3] as u32;
            d[0] = ((s[2] as u32 * a + 127) / 255) as u8;
            d[1] = ((s[1] as u32 * a + 127) / 255) as u8;
            d[2] = ((s[0] as u32 * a + 127) / 255) as u8;
            d[3] = s[3];
        }
        let mask = CreateBitmap(size as i32, size as i32, 1, 1, None);
        let icon_info = ICONINFO { fIcon: true.into(), xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
        let icon = CreateIconIndirect(&icon_info).unwrap_or_default();
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        icon
    }
}

/// Take the icon of the main window `hwnd` away without the [`Tray`] that put
/// it there. For when the app is going down in a hurry and cannot reach it;
/// an icon left behind would sit in the notification area until pointed at.
pub fn remove_for(hwnd: HWND) {
    let data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ID,
        ..Default::default()
    };
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &data);
    }
}

impl Tray {
    /// `visible` is false only for the self-test, which has no need of an icon.
    pub fn new(hwnd: HWND, visible: bool) -> Tray {
        let mut tray = Tray { hwnd, icon: make_icon(), added: false };
        if visible {
            tray.add();
        }
        tray
    }

    fn data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ID,
            ..Default::default()
        }
    }

    /// Add the icon. Also called again if Explorer restarts and forgets it.
    pub fn add(&mut self) {
        let mut data = self.data();
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        data.uCallbackMessage = WM_TRAY;
        data.hIcon = self.icon;
        copy_into(&mut data.szTip, "Coalesce");
        self.added = unsafe { Shell_NotifyIconW(NIM_ADD, &data).as_bool() };
        if !self.added {
            crate::log!("could not add the tray icon (will retry when the taskbar appears)");
        }
    }

    pub fn remove(&mut self) {
        if self.added {
            let data = self.data();
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &data);
            }
            self.added = false;
        }
    }

    /// A small pop-up message next to the tray icon.
    pub fn balloon(&self, title: &str, text: &str) {
        let mut data = self.data();
        data.uFlags = NIF_INFO;
        data.dwInfoFlags = NIIF_INFO;
        copy_into(&mut data.szInfoTitle, title);
        copy_into(&mut data.szInfo, text);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
        }
    }
}

/// Show the menu at the cursor and return the chosen item's id. This runs a
/// message loop of its own until the menu closes.
pub fn show_menu(hwnd: HWND, items: &[Item]) -> Option<u32> {
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        for item in items {
            let _ = match item {
                Item::Label(text) => AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, &HSTRING::from(text.as_str())),
                Item::Check { id, text, checked } => {
                    let flags = if *checked { MF_STRING | MF_CHECKED } else { MF_STRING };
                    AppendMenuW(menu, flags, *id as usize, &HSTRING::from(*text))
                }
                Item::Action { id, text } => AppendMenuW(menu, MF_STRING, *id as usize, &HSTRING::from(*text)),
                Item::Separator => AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()),
            };
        }
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        // Without this the menu does not close when clicking elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let chosen = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            None,
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        (chosen.0 != 0).then_some(chosen.0 as u32)
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.remove();
        if !self.icon.is_invalid() {
            unsafe {
                let _ = DestroyIcon(self.icon);
            }
        }
    }
}

/// The class name of the hidden main window, also used to find a running copy.
pub const MAIN_CLASS: PCWSTR = w!("CoalesceMain");
