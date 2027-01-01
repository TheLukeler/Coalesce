//! The strips that lie in the gaps between grouped windows and take the
//! mouse there. They cannot be seen. Dragging one moves the seam; clicking
//! one breaks it. Without them a click in a gap would land on whatever
//! happens to be behind the group.

use objc2::rc::Retained;
use objc2::{define_class, msg_send, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSCursor, NSEvent, NSPanel, NSTrackingArea, NSTrackingAreaOptions,
    NSView, NSWindowAnimationBehavior, NSWindowCollectionBehavior, NSWindowOrderingMode,
    NSWindowStyleMask,
};
use objc2_foundation::{NSObjectProtocol, NSPoint, NSRect, NSSize};
use std::cell::Cell;

use super::desk::Screens;
use super::overlay::Stack;
use crate::engine::Seam;
use crate::geom::{Axis, Rect};
use crate::layout::WinId;

/// A seam is never thinner than this to the mouse.
const MIN_GRIP: f64 = 8.0;

struct Ivars {
    index: usize,
    /// The seam runs up and down, so it is dragged sideways.
    sideways: Cell<bool>,
}

define_class!(
    // SAFETY: NSView has no subclassing requirements beyond living on the
    // main thread, and this type has no Drop implementation.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "CoalesceSeamView"]
    #[ivars = Ivars]
    struct SeamView;

    impl SeamView {
        /// The first click counts, whichever app is in front.
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, _event: &NSEvent) {
            let index = self.ivars().index;
            super::with_app(|app| app.seam_press(index));
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, _event: &NSEvent) {
            super::with_app(|app| app.seam_move());
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, _event: &NSEvent) {
            super::with_app(|app| app.seam_release());
        }

        #[unsafe(method(cursorUpdate:))]
        fn cursor_update(&self, _event: &NSEvent) {
            self.show_cursor();
        }

        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, _event: &NSEvent) {
            self.show_cursor();
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            NSCursor::arrowCursor().set();
        }
    }

    unsafe impl NSObjectProtocol for SeamView {}
);

impl SeamView {
    fn new(mtm: MainThreadMarker, index: usize) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Ivars { index, sideways: Cell::new(true) });
        unsafe { msg_send![super(this), init] }
    }

    #[allow(deprecated)]
    fn show_cursor(&self) {
        let cursor =
            if self.ivars().sideways.get() { NSCursor::resizeLeftRightCursor() } else { NSCursor::resizeUpDownCursor() };
        cursor.set();
    }
}

struct Strip {
    window: Retained<NSPanel>,
    view: Retained<SeamView>,
    seam: Option<Seam>,
    members: Vec<u32>,
    rect: Rect,
    visible: bool,
}

impl Strip {
    fn new(mtm: MainThreadMarker, index: usize) -> Strip {
        let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(8.0, 8.0));
        let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
        let window = NSPanel::initWithContentRect_styleMask_backing_defer(
            NSPanel::alloc(mtm),
            rect,
            style,
            NSBackingStoreType::Buffered,
            false,
        );
        unsafe { window.setReleasedWhenClosed(false) };
        window.setOpaque(false);
        // As close to clear as it can be and still be hit by the mouse.
        window.setBackgroundColor(Some(&NSColor::colorWithWhite_alpha(0.5, 0.01)));
        window.setHasShadow(false);
        window.setIgnoresMouseEvents(false);
        window.setHidesOnDeactivate(false);
        window.setBecomesKeyOnlyIfNeeded(true);
        window.setAnimationBehavior(NSWindowAnimationBehavior::None);
        window.setLevel(0);
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Transient
                | NSWindowCollectionBehavior::IgnoresCycle
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
        let view = SeamView::new(mtm, index);
        let options = NSTrackingAreaOptions::MouseEnteredAndExited
            | NSTrackingAreaOptions::CursorUpdate
            | NSTrackingAreaOptions::ActiveAlways
            | NSTrackingAreaOptions::InVisibleRect;
        let area = unsafe {
            NSTrackingArea::initWithRect_options_owner_userInfo(NSTrackingArea::alloc(), rect, options, Some(&view), None)
        };
        view.addTrackingArea(&area);
        window.setContentView(Some(&view));
        Strip { window, view, seam: None, members: Vec::new(), rect: Rect::default(), visible: false }
    }

    fn number(&self) -> u32 {
        self.window.windowNumber().max(0) as u32
    }

    fn hide(&mut self) {
        if self.visible {
            self.window.orderOut(None);
            self.visible = false;
        }
    }
}

pub struct Seams {
    mtm: MainThreadMarker,
    strips: Vec<Strip>,
}

impl Seams {
    pub fn new(mtm: MainThreadMarker) -> Seams {
        Seams { mtm, strips: Vec::new() }
    }

    /// Lay a strip along each of these seams, given with the windows of the
    /// group it belongs to. Returns true if any of them still has to be
    /// put in order on screen with [`Seams::restack`].
    pub fn sync(&mut self, seams: Vec<(Seam, Vec<WinId>)>, screens: &Screens) -> bool {
        while self.strips.len() < seams.len() {
            self.strips.push(Strip::new(self.mtm, self.strips.len()));
        }
        for strip in self.strips.iter_mut().skip(seams.len()) {
            strip.seam = None;
            strip.hide();
        }
        let mut waiting = false;
        for (strip, (seam, members)) in self.strips.iter_mut().zip(seams) {
            let axis = seam.side.axis();
            let grow = (MIN_GRIP - seam.rect.extent(axis)).max(0.0) / 2.0;
            let rect = seam.rect.with_span(axis, seam.rect.start(axis) - grow, seam.rect.extent(axis) + 2.0 * grow);
            if strip.rect != rect {
                strip.rect = rect;
                strip.view.ivars().sideways.set(axis == Axis::H);
                let f = screens.to_cocoa(&rect);
                strip.window.setFrame_display(NSRect::new(NSPoint::new(f.0, f.1), NSSize::new(f.2, f.3)), true);
            }
            strip.seam = Some(seam);
            strip.members = members.into_iter().map(|m| m as u32).collect();
            waiting |= !strip.visible;
        }
        waiting
    }

    /// Keep every strip next to the frontmost window of its group, and out
    /// of sight while not all of the group is to be seen. Just under that
    /// window does as well as just above: the strip lies beside it.
    pub fn restack(&mut self, stack: &Stack) {
        for strip in self.strips.iter_mut().filter(|s| s.seam.is_some()) {
            let shown = strip.members.iter().all(|m| stack.position(*m).is_some());
            let Some(top) = stack.highest(&strip.members).filter(|_| shown) else {
                strip.hide();
                continue;
            };
            let own = strip.number();
            if !strip.visible || !(stack.directly_above(own, top) || stack.directly_below(own, top)) {
                strip.window.orderWindow_relativeTo(NSWindowOrderingMode::Above, top as isize);
                strip.visible = true;
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.strips.iter().all(|s| s.seam.is_none())
    }

    pub fn seam_at(&self, index: usize) -> Option<Seam> {
        self.strips.get(index).and_then(|s| s.seam)
    }

    /// For the self-test: how many strips are out.
    pub fn showing(&self) -> usize {
        self.strips.iter().filter(|s| s.visible).count()
    }
}

impl Drop for Seams {
    fn drop(&mut self) {
        for s in &self.strips {
            s.window.orderOut(None);
            s.window.close();
        }
    }
}
