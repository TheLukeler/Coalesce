//! The menu bar item and its menu.

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject};
use objc2::{define_class, msg_send, sel, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSControlStateValueOff, NSControlStateValueOn, NSImage, NSMenu, NSMenuItem, NSStatusBar,
    NSStatusItem, NSVariableStatusItemLength,
};
use objc2_foundation::{NSObjectProtocol, NSString};

pub const ID_ENABLED: u32 = 10;
pub const ID_GLOW: u32 = 11;
pub const ID_ANIMATE: u32 = 12;
pub const ID_GROUP_MIN: u32 = 13;
pub const ID_GROUP_RAISE: u32 = 14;
pub const ID_FRAME: u32 = 15;
pub const ID_UNGROUP: u32 = 20;
pub const ID_LOGIN: u32 = 30;
pub const ID_UPDATE: u32 = 31;
pub const ID_LOG: u32 = 32;
pub const ID_HELP: u32 = 33;
pub const ID_PERMISSION: u32 = 34;
pub const ID_QUIT: u32 = 40;

define_class!(
    // SAFETY: NSObject has no subclassing requirements and this type has no
    // Drop implementation.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "CoalesceMenuTarget"]
    struct MenuTarget;

    impl MenuTarget {
        /// Every menu item sends this; its tag says which one it was.
        #[unsafe(method(menuAction:))]
        fn menu_action(&self, sender: &NSMenuItem) {
            super::on_menu(sender.tag() as u32);
        }
    }

    unsafe impl NSObjectProtocol for MenuTarget {}
);

impl MenuTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}

pub struct Menu {
    /// Kept alive for as long as the item should stay in the menu bar.
    _item: Retained<NSStatusItem>,
    _target: Retained<MenuTarget>,
    status: Retained<NSMenuItem>,
    permission: Retained<NSMenuItem>,
    checks: Vec<(u32, Retained<NSMenuItem>)>,
}

fn item(mtm: MainThreadMarker, title: &str, id: u32, target: &MenuTarget) -> Retained<NSMenuItem> {
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(title),
            Some(sel!(menuAction:)),
            &NSString::from_str(""),
        )
    };
    item.setTag(id as isize);
    let target: &AnyObject = target;
    unsafe { item.setTarget(Some(target)) };
    item
}

impl Menu {
    pub fn new(mtm: MainThreadMarker) -> Menu {
        let target = MenuTarget::new(mtm);
        let status_item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        if let Some(button) = status_item.button(mtm) {
            let symbol = NSImage::imageWithSystemSymbolName_accessibilityDescription(
                &NSString::from_str("rectangle.split.2x1"),
                Some(&NSString::from_str("Coalesce")),
            );
            match symbol {
                Some(image) => {
                    // A template image follows the menu bar's light or dark look.
                    image.setTemplate(true);
                    button.setImage(Some(&image));
                }
                None => button.setTitle(&NSString::from_str("◫")),
            }
        }

        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);

        let status = item(mtm, "Coalesce", 0, &target);
        status.setEnabled(false);
        menu.addItem(&status);
        let permission = item(mtm, "Allow window control in Settings…", ID_PERMISSION, &target);
        permission.setHidden(true);
        menu.addItem(&permission);
        menu.addItem(&NSMenuItem::separatorItem(mtm));

        let mut checks = Vec::new();
        for (id, title) in [
            (ID_ENABLED, "Snap Windows Together"),
            (ID_GLOW, "Liquid Glass"),
            (ID_FRAME, "Keep a Glass Frame Round Groups"),
            (ID_ANIMATE, "Animate Windows"),
            (ID_GROUP_MIN, "Minimize a Group Together"),
            (ID_GROUP_RAISE, "Bring a Group Forward Together"),
        ] {
            let it = item(mtm, title, id, &target);
            menu.addItem(&it);
            checks.push((id, it));
        }
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&item(mtm, "Ungroup All Windows", ID_UNGROUP, &target));
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let login = item(mtm, "Open at Login", ID_LOGIN, &target);
        menu.addItem(&login);
        checks.push((ID_LOGIN, login));
        menu.addItem(&item(mtm, "Check for Updates", ID_UPDATE, &target));
        menu.addItem(&item(mtm, "Show Log File", ID_LOG, &target));
        menu.addItem(&item(mtm, "How It Works", ID_HELP, &target));
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&item(mtm, "Quit Coalesce", ID_QUIT, &target));

        status_item.setMenu(Some(&menu));
        Menu { _item: status_item, _target: target, status, permission, checks }
    }

    /// The greyed line at the top: version and update state.
    pub fn set_status(&self, text: &str) {
        self.status.setTitle(&NSString::from_str(text));
    }

    pub fn set_check(&self, id: u32, on: bool) {
        if let Some((_, item)) = self.checks.iter().find(|(i, _)| *i == id) {
            item.setState(if on { NSControlStateValueOn } else { NSControlStateValueOff });
        }
    }

    /// Show the shortcut to Accessibility settings while permission is missing.
    pub fn set_permission_needed(&self, needed: bool) {
        self.permission.setHidden(!needed);
    }
}
