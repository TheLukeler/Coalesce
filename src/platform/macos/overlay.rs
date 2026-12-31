//! The see-through window the liquid outline is drawn on. Borderless, clear,
//! above ordinary windows, and deaf to the mouse.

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
    NSBackingStoreType, NSColor, NSWindow, NSWindowAnimationBehavior, NSWindowCollectionBehavior,
    NSWindowStyleMask,
};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use objc2_quartz_core::{kCAFilterLinear, kCAGravityResize, CALayer};

use super::desk::Screens;
use crate::glow::{self, GlowScene, Plan};

/// Above normal and floating windows, below menus and the Dock.
const LEVEL: isize = 5;
/// Most pixels worth drawing per frame; beyond this the picture is drawn a
/// little coarser and scaled up, which a soft glow hides well.
const PIXEL_BUDGET: f64 = 2.6e6;

pub struct Overlay {
    window: Retained<NSWindow>,
    layer: Retained<CALayer>,
    visible: bool,
    /// The buffer of the frame before last, reused once AppKit lets go of it.
    spare: Option<Arc<Vec<u8>>>,
    current: Option<Arc<Vec<u8>>>,
}

impl Overlay {
    pub fn new(mtm: MainThreadMarker) -> Option<Overlay> {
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
        window.setLevel(LEVEL);
        window.setAnimationBehavior(NSWindowAnimationBehavior::None);
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
        let view = window.contentView()?;
        view.setWantsLayer(true);
        let layer = view.layer()?;
        unsafe {
            layer.setContentsGravity(kCAGravityResize);
            layer.setMagnificationFilter(kCAFilterLinear);
        }
        Some(Overlay { window, layer, visible: false, spare: None, current: None })
    }

    /// Draw the scene and put it on screen.
    pub fn show(&mut self, scene: &GlowScene, screens: &Screens) {
        let clip = screens.bounds();
        let Some(area) = glow::bounds(scene).and_then(|b| b.intersect(&clip)) else {
            self.hide();
            return;
        };
        let backing = screens.nearest(&area).map(|s| s.scale).unwrap_or(2.0);
        let ppu = backing.min((PIXEL_BUDGET / area.area().max(1.0)).sqrt()).max(1.0);
        let Some(plan) = Plan::new(scene, ppu, Some(&clip)) else {
            self.hide();
            return;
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

        let frame = screens.to_cocoa(&crate::geom::Rect::new(plan.origin.x, plan.origin.y, plan.size.0, plan.size.1));
        let rect = NSRect::new(NSPoint::new(frame.0, frame.1), NSSize::new(frame.2, frame.3));
        unsafe {
            // A CGImage is a valid value for a layer's contents.
            let object = &*(image.as_ptr() as *const AnyObject);
            self.layer.setContents(Some(object));
        }
        self.window.setFrame_display(rect, true);
        if !self.visible {
            self.window.orderFrontRegardless();
            self.visible = true;
        }
        self.spare = self.current.replace(buffer);
    }

    pub fn hide(&mut self) {
        if self.visible {
            self.window.orderOut(None);
            unsafe { self.layer.setContents(None) };
            self.visible = false;
        }
        self.spare = None;
        self.current = None;
    }
}
