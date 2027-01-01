//! The see-through windows the liquid glass is drawn on. Every picture (the
//! standing frame of one group, or the liquid between two loose windows) has
//! a window of its own: borderless, clear and deaf to the mouse.
//!
//! Each is kept directly above the windows it belongs to, so that whatever
//! is in front of those windows is in front of their glass as well. That
//! means ordering one of our windows relative to another application's. If
//! this Mac turns out not to honour that, the glass falls back to floating
//! above ordinary windows, and a group's frame then only shows while that
//! group is the one in front.

use std::collections::HashMap;
use std::sync::Arc;

use core_graphics::base::{kCGBitmapByteOrder32Little, kCGImageAlphaPremultipliedFirst, kCGRenderingIntentDefault};
use core_graphics::color_space::CGColorSpace;
use core_graphics::data_provider::CGDataProvider;
use core_graphics::image::CGImage;
use foreign_types::ForeignType;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSViewLayerContentsRedrawPolicy, NSWindow, NSWindowAnimationBehavior,
    NSWindowCollectionBehavior, NSWindowOrderingMode, NSWindowStyleMask,
};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use objc2_quartz_core::{kCAFilterLinear, kCAGravityResize, CALayer};

use super::desk::Screens;
use crate::geom::Rect;
use crate::glow::{self, GlowScene, Plan};
use crate::layout::WinId;

/// Where ordinary windows live.
const NORMAL_LEVEL: isize = 0;
/// Above normal and floating windows, below menus and the Dock.
const FLOATING_LEVEL: isize = 5;
/// Most pixels worth drawing per frame while things are moving; beyond this
/// the picture is drawn a little coarser and scaled up. A picture that has
/// come to rest is drawn once more at full sharpness.
const BUDGET_MOVING: f64 = 2.6e6;
const BUDGET_STILL: f64 = 9.0e6;

/// The windows on screen, front to back, ours included.
pub struct Stack {
    /// (window number, owning process)
    pub ids: Vec<(u32, i32)>,
    pub own_pid: i32,
    /// The frontmost ordinary window of another application.
    pub front: Option<u32>,
    /// The window in the user's hand, if any.
    pub dragging: Option<u32>,
}

impl Stack {
    pub fn position(&self, id: u32) -> Option<usize> {
        self.ids.iter().position(|(w, _)| *w == id)
    }

    /// The frontmost of these windows that is on screen.
    pub fn highest(&self, of: &[u32]) -> Option<u32> {
        self.ids.iter().map(|(w, _)| *w).find(|w| of.contains(w))
    }

    /// Is `glass` in front of `window` with nothing but our own windows
    /// between the two?
    pub fn directly_above(&self, glass: u32, window: u32) -> bool {
        let (Some(g), Some(w)) = (self.position(glass), self.position(window)) else { return false };
        g < w && self.ids[g + 1..w].iter().all(|(_, pid)| *pid == self.own_pid)
    }

    /// Is `glass` behind `window` with nothing but our own windows between
    /// the two?
    pub fn directly_below(&self, glass: u32, window: u32) -> bool {
        let (Some(g), Some(w)) = (self.position(glass), self.position(window)) else { return false };
        w < g && self.ids[w + 1..g].iter().all(|(_, pid)| *pid == self.own_pid)
    }
}

/// One picture of glass on screen.
struct Overlay {
    window: Retained<NSWindow>,
    layer: Retained<CALayer>,
    visible: bool,
    floating: bool,
    /// The buffer of the frame before last, reused once AppKit lets go of it.
    spare: Option<Arc<Vec<u8>>>,
    current: Option<Arc<Vec<u8>>>,
    /// What it is showing, where that picture's top-left corner is in
    /// desktop units and how big it is, and whether it is whole (not cut off
    /// at the edge of the screens) and so can be moved instead of redrawn.
    scene: Option<GlowScene>,
    area: Rect,
    whole: bool,
    /// The windows it belongs directly above.
    above: Vec<u32>,
    /// It was asked to sit above this window. Checked later to learn whether
    /// this Mac honours such requests.
    asked: Option<u32>,
    draws: u32,
    moves: u32,
}

impl Overlay {
    fn new(mtm: MainThreadMarker, floating: bool) -> Option<Overlay> {
        let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(16.0, 16.0));
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                rect,
                NSWindowStyleMask::Borderless,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        unsafe { window.setReleasedWhenClosed(false) };
        window.setOpaque(false);
        window.setBackgroundColor(Some(&NSColor::clearColor()));
        window.setHasShadow(false);
        window.setIgnoresMouseEvents(true);
        window.setAnimationBehavior(NSWindowAnimationBehavior::None);
        let view = window.contentView()?;
        view.setWantsLayer(true);
        // The picture is put straight into the view's layer. AppKit must
        // leave it there, and not redraw the (empty) view over it each time
        // the window changes size.
        view.setLayerContentsRedrawPolicy(NSViewLayerContentsRedrawPolicy::Never);
        let layer = view.layer()?;
        unsafe {
            layer.setContentsGravity(kCAGravityResize);
            layer.setMagnificationFilter(kCAFilterLinear);
        }
        let mut overlay = Overlay {
            window,
            layer,
            visible: false,
            floating: !floating,
            spare: None,
            current: None,
            scene: None,
            area: Rect::default(),
            whole: false,
            above: Vec::new(),
            asked: None,
            draws: 0,
            moves: 0,
        };
        overlay.set_floating(floating);
        Some(overlay)
    }

    fn number(&self) -> u32 {
        self.window.windowNumber().max(0) as u32
    }

    fn set_floating(&mut self, floating: bool) {
        if self.floating == floating {
            return;
        }
        self.floating = floating;
        self.window.setLevel(if floating { FLOATING_LEVEL } else { NORMAL_LEVEL });
        // On every Space (it is hidden whenever its windows are not on the
        // one in view), out of Mission Control and the window cycle.
        let in_mission_control = if floating {
            NSWindowCollectionBehavior::Stationary
        } else {
            NSWindowCollectionBehavior::Transient
        };
        self.window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | in_mission_control
                | NSWindowCollectionBehavior::IgnoresCycle
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
    }

    fn set_frame(&self, area: &Rect, screens: &Screens) {
        let f = screens.to_cocoa(area);
        self.window.setFrame_display(NSRect::new(NSPoint::new(f.0, f.1), NSSize::new(f.2, f.3)), true);
    }

    /// Put the scene on screen. Returns false if there was nothing to draw.
    fn show(&mut self, scene: &GlowScene, screens: &Screens) -> bool {
        let clip = screens.bounds();
        let Some(bounds) = glow::bounds(scene) else {
            return false;
        };
        let inside = bounds.x >= clip.x
            && bounds.y >= clip.y
            && bounds.right() <= clip.right()
            && bounds.bottom() <= clip.bottom();

        // The same picture somewhere else only needs the window moved. That
        // is what makes a frame keep up with a group being dragged. A picture
        // that was drawn coarse while moving is drawn afresh once it rests.
        let moved = match (&self.scene, self.whole && inside && self.current.is_some()) {
            (Some(prev), true) if prev.still || !scene.still => prev.moved_to(scene),
            _ => None,
        };
        if let Some((dx, dy)) = moved {
            if dx != 0.0 || dy != 0.0 {
                self.moves += 1;
                self.area = self.area.translate(dx, dy);
                let area = self.area;
                self.set_frame(&area, screens);
            }
            self.scene = Some(scene.clone());
            return true;
        }

        let Some(area) = bounds.intersect(&clip) else {
            return false;
        };
        let backing = screens.nearest(&area).map(|s| s.scale).unwrap_or(2.0);
        let budget = if scene.still { BUDGET_STILL } else { BUDGET_MOVING };
        let ppu = backing.min((budget / area.area().max(1.0)).sqrt()).max(1.0);
        let Some(plan) = Plan::new(scene, ppu, Some(&clip)) else {
            return false;
        };

        // Reuse an old buffer if AppKit has released the image that used it.
        let mut pixels = self
            .spare
            .take()
            .and_then(|arc| Arc::try_unwrap(arc).ok())
            .unwrap_or_default();
        pixels.resize(plan.byte_len(), 0);
        plan.draw(&mut pixels);

        let buffer = Arc::new(pixels);
        let provider = CGDataProvider::from_buffer(buffer.clone());
        let image = CGImage::new(
            plan.width,
            plan.height,
            8,
            32,
            plan.width * 4,
            &CGColorSpace::create_device_rgb(),
            // Premultiplied BGRA, exactly what the renderer writes.
            kCGBitmapByteOrder32Little | kCGImageAlphaPremultipliedFirst,
            &provider,
            true,
            kCGRenderingIntentDefault,
        );
        unsafe {
            // A CGImage is a valid value for a layer's contents.
            let object = &*(image.as_ptr() as *const AnyObject);
            self.layer.setContents(Some(object));
        }
        self.area = Rect::new(plan.origin.x, plan.origin.y, plan.size.0, plan.size.1);
        let area = self.area;
        self.set_frame(&area, screens);
        self.spare = self.current.replace(buffer);
        self.whole = !plan.clipped;
        self.scene = Some(scene.clone());
        self.draws += 1;
        true
    }

    /// Show or hide the window to match the windows it belongs to, and put
    /// it in order among the other windows on screen. `undisturbed` says
    /// that nothing the user did since the last time could have changed the
    /// order.
    fn place(&mut self, layer: u32, stack: &Stack, undisturbed: bool) {
        if self.scene.is_none() {
            return;
        }
        // Windows on another Space, minimized, or of a hidden application
        // are not in the list of what is on screen, and their glass goes too.
        let top = stack.highest(&self.above);
        let mut showing = top.is_some();
        if self.floating && layer != 0 {
            // Floating glass would cover whatever is in front of its group,
            // so it only shows while the group itself is in front.
            let in_front = stack.front.is_some_and(|f| self.above.contains(&f) || stack.dragging == Some(f));
            showing &= in_front;
        }
        let Some(top) = top.filter(|_| showing) else {
            if self.visible {
                self.window.orderOut(None);
                self.visible = false;
            }
            self.asked = None;
            return;
        };
        if self.floating {
            if !self.visible {
                self.window.orderFrontRegardless();
            }
        } else {
            let own = self.number();
            // Asked to go above this very window and put just under it
            // instead, with nothing having happened since: that is macOS
            // declining to put our window over the one being worked in.
            // Asking again would change nothing, and just under it looks
            // the same, since the glass lies round the window, not on it.
            let settled_under = undisturbed && self.asked == Some(top) && stack.directly_below(own, top);
            if !self.visible || !(stack.directly_above(own, top) || settled_under) {
                self.window.orderWindow_relativeTo(NSWindowOrderingMode::Above, top as isize);
                self.asked = Some(top);
            }
        }
        self.visible = true;
    }

    fn hide(&mut self) {
        if self.visible {
            self.window.orderOut(None);
            self.visible = false;
        }
        unsafe { self.layer.setContents(None) };
        self.scene = None;
        self.asked = None;
        self.spare = None;
        self.current = None;
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        self.window.orderOut(None);
        self.window.close();
    }
}

/// Every picture of glass on screen, by layer.
pub struct Glass {
    mtm: MainThreadMarker,
    layers: HashMap<u32, Overlay>,
    /// True once it is clear that this Mac will not order our windows among
    /// another application's.
    floating: bool,
    /// How often in a row an overlay was not where it had been asked to go,
    /// and whether it has ever been.
    misses: u8,
    proven: bool,
    /// The user has clicked since the overlays were last put in order, so
    /// anything out of place may be their doing rather than a failure.
    clicked: bool,
    last_front: Option<u32>,
    /// Said once in the log: glass asked above the window in front is kept
    /// just under it on this Mac.
    noted_under: bool,
}

impl Glass {
    pub fn new(mtm: MainThreadMarker) -> Glass {
        Glass {
            mtm,
            layers: HashMap::new(),
            floating: false,
            misses: 0,
            proven: false,
            clicked: false,
            last_front: None,
            noted_under: false,
        }
    }

    /// Draw a layer. Call [`Glass::restack`] afterwards if `above` may have
    /// changed or the layer is new; that is what puts it on screen.
    /// Returns true when it needs that.
    pub fn show(&mut self, layer: u32, scene: &GlowScene, above: &[WinId], screens: &Screens) -> bool {
        if !self.layers.contains_key(&layer) {
            match Overlay::new(self.mtm, self.floating) {
                Some(o) => {
                    self.layers.insert(layer, o);
                }
                None => {
                    crate::log!("could not create an overlay window; the glass will not show");
                    return false;
                }
            }
        }
        let Some(o) = self.layers.get_mut(&layer) else { return false };
        let above: Vec<u32> = above.iter().map(|id| *id as u32).collect();
        let changed = o.above != above || !o.visible;
        o.above = above;
        if !o.show(scene, screens) {
            o.hide();
            return false;
        }
        changed
    }

    /// Take a layer down. Layer 0 comes and goes with every drag, so its
    /// window is kept; a group's window goes when the group does.
    pub fn hide(&mut self, layer: u32) {
        if layer == 0 {
            if let Some(o) = self.layers.get_mut(&layer) {
                o.hide();
            }
        } else {
            self.layers.remove(&layer);
        }
    }

    /// Note that the user pressed the mouse: the stacking order may be about
    /// to change through no fault of ours.
    pub fn clicked(&mut self) {
        self.clicked = true;
    }

    pub fn is_empty(&self) -> bool {
        self.layers.values().all(|o| o.scene.is_none())
    }

    /// Check every picture's place among the windows on screen and whether
    /// it should be showing at all.
    pub fn restack(&mut self, stack: &Stack) {
        // Only judge the order, or rely on it, if nothing the user did since
        // last time could have changed it.
        let undisturbed = !self.clicked && self.last_front == stack.front && stack.dragging.is_none();
        if !self.floating {
            // Did the order asked for last time hold? Above the window is
            // what was asked. Just under it, when it is the window in front,
            // is macOS keeping another application's window off the one
            // being worked in: not what was asked, but it looks the same.
            let mut above = 0;
            let mut under = 0;
            let mut astray = 0;
            for o in self.layers.values().filter(|o| o.visible) {
                let Some(w) = o.asked else { continue };
                // A window that has since gone says nothing either way.
                if stack.position(w).is_none() {
                    continue;
                }
                if stack.directly_above(o.number(), w) {
                    above += 1;
                } else if stack.front == Some(w) && stack.directly_below(o.number(), w) {
                    under += 1;
                } else {
                    astray += 1;
                }
            }
            if undisturbed && above + under + astray > 0 {
                if astray == 0 {
                    self.proven |= above > 0;
                    self.misses = 0;
                    if under > 0 && !self.noted_under {
                        self.noted_under = true;
                        crate::log!("this Mac keeps glass that was asked above the window in front just under it instead; leaving it there");
                    }
                } else if !self.proven {
                    self.misses += 1;
                }
            }
            if self.misses >= 3 {
                crate::log!(
                    "this Mac does not keep our glass in order among other apps' windows; \
                     letting it float instead (a group's frame will show only while the group is in front)"
                );
                self.floating = true;
                for o in self.layers.values_mut() {
                    o.window.orderOut(None);
                    o.visible = false;
                    o.set_floating(true);
                }
            }
        }
        self.clicked = false;
        self.last_front = stack.front;
        for (layer, o) in self.layers.iter_mut() {
            o.place(*layer, stack, undisturbed);
        }
    }

    /// For the self-test: is this layer showing, directly above `window`?
    pub fn directly_above(&self, layer: u32, window: u32, stack: &Stack) -> Option<bool> {
        let o = self.layers.get(&layer)?;
        if !o.visible {
            return None;
        }
        Some(stack.directly_above(o.number(), window))
    }

    /// For the self-test: is this layer showing, directly behind `window`?
    pub fn directly_below(&self, layer: u32, window: u32, stack: &Stack) -> Option<bool> {
        let o = self.layers.get(&layer)?;
        if !o.visible {
            return None;
        }
        Some(stack.directly_below(o.number(), window))
    }

    /// For the self-test: is this layer showing, and does its window take in
    /// everything its picture is meant to cover?
    pub fn covers(&self, layer: u32, screens: &Screens) -> Option<bool> {
        let o = self.layers.get(&layer)?;
        if !o.visible {
            return None;
        }
        let want = glow::bounds(o.scene.as_ref()?)?.intersect(&screens.bounds())?;
        let have = o.area;
        Some(have.x <= want.x && have.y <= want.y && have.right() >= want.right() && have.bottom() >= want.bottom())
    }

    /// For the self-test: how often a layer was drawn, and how often moved
    /// without being drawn again.
    pub fn counts(&self, layer: u32) -> (u32, u32) {
        self.layers.get(&layer).map(|o| (o.draws, o.moves)).unwrap_or((0, 0))
    }

    /// For the self-test: has the glass given up on being ordered among
    /// other applications' windows?
    pub fn is_floating(&self) -> bool {
        self.floating
    }
}
