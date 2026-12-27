//! Pinned screenshots: floating windows above the rest that can be moved and zoomed.

use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::path::PathBuf;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAutoresizingMaskOptions, NSBackingStoreType, NSBeep, NSBezierPath, NSButton, NSColor, NSControlStateValueOff,
    NSControlStateValueOn, NSEvent, NSEventModifierFlags, NSGraphicsContext, NSMenu, NSMenuItem, NSPanel, NSResponder,
    NSScreen, NSTrackingArea, NSTrackingAreaOptions, NSView, NSWindow, NSWindowStyleMask,
};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{CGContext, CGImage, CGInterpolationQuality};
use objc2_foundation::{NSObject, NSPoint, NSRect, NSSize, NSString, ns_string};

use crate::capture::Shot;
use crate::{assets, geometry, glass, keys, output, preview};

const ZOOMS: [f64; 3] = [0.5, 1.0, 2.0];
const TRANSLUCENT_ALPHA: f64 = 0.5;
const CLOSE_SIZE: f64 = 24.0;
const CLOSE_INSET: f64 = 8.0;

thread_local! {
    static PINS: RefCell<Vec<Retained<PinPanel>>> = const { RefCell::new(Vec::new()) };
    // Where the last screenshot was, to pin it in the same place.
    static LAST_SHOT: RefCell<Option<Shot>> = const { RefCell::new(None) };
}

define_class!(
    #[unsafe(super(NSPanel, NSWindow, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    struct PinPanel;

    impl PinPanel {
        // A borderless window gets no keyboard by default, and Esc and ⌘C do not work without it.
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            true
        }
    }
);

struct PinIvars {
    image: CFRetained<CGImage>,
    /// Screenshot pixels per point of the screen it was captured on.
    scale: f64,
    zoom: Cell<f64>,
    translucent: Cell<bool>,
    close_pill: OnceCell<Retained<NSView>>,
}

define_class!(
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = PinIvars]
    struct PinView;

    impl PinView {
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            let bounds = self.bounds();
            if let Some(context) = NSGraphicsContext::currentContext().map(|c| c.CGContext()) {
                CGContext::set_interpolation_quality(Some(&context), CGInterpolationQuality::High);
                CGContext::draw_image(Some(&context), bounds, Some(&self.ivars().image));
            }
            // Dual-contrast hairline rim keeps the pin visible over matching dark or light windows.
            NSColor::colorWithWhite_alpha(0.0, 0.35).setStroke();
            NSBezierPath::strokeRect(bounds);
            let inner = NSRect::new(
                NSPoint::new(bounds.origin.x + 1.0, bounds.origin.y + 1.0),
                NSSize::new((bounds.size.width - 2.0).max(0.0), (bounds.size.height - 2.0).max(0.0)),
            );
            NSColor::colorWithWhite_alpha(1.0, 0.28).setStroke();
            NSBezierPath::strokeRect(inner);
        }

        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, _event: &NSEvent) {
            if let Some(pill) = self.ivars().close_pill.get() {
                glass::set_visible(pill, true, 0.14, 0.10);
            }
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            if let Some(pill) = self.ivars().close_pill.get() {
                glass::set_visible(pill, false, 0.14, 0.10);
            }
        }

        // A double click closes, a single click drags the window by any point.
        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            if event.clickCount() == 2 {
                self.close();
            } else if let Some(window) = self.window() {
                window.performWindowDragWithEvent(event);
            }
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            if event.keyCode() == keys::ESCAPE {
                self.close();
            } else {
                unsafe { msg_send![super(self), keyDown: event] }
            }
        }

        #[unsafe(method(performKeyEquivalent:))]
        fn perform_key_equivalent(&self, event: &NSEvent) -> bool {
            let command = event.modifierFlags().contains(NSEventModifierFlags::Command);
            let handled = if command {
                match event.keyCode() {
                    keys::C => {
                        self.copy();
                        true
                    }
                    keys::W => {
                        self.close();
                        true
                    }
                    keys::EQUAL => {
                        self.step_zoom(1);
                        true
                    }
                    keys::MINUS => {
                        self.step_zoom(-1);
                        true
                    }
                    keys::ZERO => {
                        self.ivars().zoom.set(1.0);
                        self.apply_zoom();
                        true
                    }
                    _ => false,
                }
            } else {
                false
            };
            handled || unsafe { msg_send![super(self), performKeyEquivalent: event] }
        }

        #[unsafe(method_id(menuForEvent:))]
        fn menu_for_event(&self, _event: &NSEvent) -> Option<Retained<NSMenu>> {
            Some(self.context_menu())
        }

        #[unsafe(method(copyPin:))]
        fn copy_pin(&self, _sender: Option<&AnyObject>) {
            self.copy();
        }

        #[unsafe(method(zoomPin:))]
        fn zoom_pin(&self, sender: &NSMenuItem) {
            if let Some(zoom) = ZOOMS.get(sender.tag() as usize) {
                self.ivars().zoom.set(*zoom);
                self.apply_zoom();
            }
        }

        #[unsafe(method(toggleTranslucent:))]
        fn toggle_translucent(&self, _sender: Option<&AnyObject>) {
            let translucent = !self.ivars().translucent.get();
            self.ivars().translucent.set(translucent);
            if let Some(window) = self.window() {
                window.setAlphaValue(if translucent { TRANSLUCENT_ALPHA } else { 1.0 });
            }
        }

        #[unsafe(method(closePin:))]
        fn close_pin(&self, _sender: Option<&AnyObject>) {
            self.close();
        }
    }
);

impl PinView {
    fn copy(&self) {
        output::copy_in_background(self.ivars().image.clone(), self.ivars().scale);
        if let Some(screen) = self.window().and_then(|w| w.screen()) {
            preview::popup_on(self.mtm(), "Copied to clipboard", &screen);
        }
    }

    fn step_zoom(&self, delta: isize) {
        let current = self.ivars().zoom.get();
        let index = ZOOMS.iter().position(|z| (*z - current).abs() < 0.01).unwrap_or(1) as isize;
        let next = (index + delta).clamp(0, ZOOMS.len() as isize - 1) as usize;
        self.ivars().zoom.set(ZOOMS[next]);
        self.apply_zoom();
    }

    fn close(&self) {
        let Some(window) = self.window() else { return };
        window.orderOut(None);
        let closed = PINS.with_borrow_mut(|pins| {
            let index = pins.iter().position(|p| p.windowNumber() == window.windowNumber())?;
            Some(pins.remove(index))
        });
        if let Some(pin) = closed {
            preview::retire(pin.into_super());
        }
    }

    fn context_menu(&self) -> Retained<NSMenu> {
        let mtm = self.mtm();
        let menu = NSMenu::new(mtm);
        self.add_item(&menu, "Copy", sel!(copyPin:), 0, false);
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        for (index, zoom) in ZOOMS.iter().enumerate() {
            let title = format!("{}%", (zoom * 100.0) as u32);
            self.add_item(&menu, &title, sel!(zoomPin:), index, *zoom == self.ivars().zoom.get());
        }
        self.add_item(&menu, "Semi-transparent", sel!(toggleTranslucent:), 0, self.ivars().translucent.get());
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        self.add_item(&menu, "Close", sel!(closePin:), 0, false);
        menu
    }

    fn add_item(&self, menu: &NSMenu, title: &str, action: Sel, tag: usize, checked: bool) {
        let item = unsafe {
            menu.addItemWithTitle_action_keyEquivalent(&NSString::from_str(title), Some(action), ns_string!(""))
        };
        unsafe { item.setTarget(Some(self)) };
        item.setTag(tag as isize);
        item.setState(if checked { NSControlStateValueOn } else { NSControlStateValueOff });
    }

    /// Window size in points: one screenshot pixel per screen pixel, multiplied by the zoom.
    fn size_on(&self, screen_scale: f64) -> NSSize {
        let image = &self.ivars().image;
        let zoom = self.ivars().zoom.get();
        NSSize::new(
            CGImage::width(Some(image)) as f64 / screen_scale * zoom,
            CGImage::height(Some(image)) as f64 / screen_scale * zoom,
        )
    }

    /// Resizes the window, keeping its top left corner in place.
    fn apply_zoom(&self) {
        let Some(window) = self.window() else { return };
        let frame = window.frame();
        let size = self.size_on(window.backingScaleFactor());
        let top = frame.origin.y + frame.size.height;
        window.setFrame_display(NSRect::new(NSPoint::new(frame.origin.x, top - size.height), size), true);
    }
}

/// Pins a screenshot above windows. If it is known where it was captured, the window goes exactly there.
pub fn open(mtm: MainThreadMarker, image: CFRetained<CGImage>, scale: f64, place: Option<NSRect>) {
    let screens = NSScreen::screens(mtm);
    let cocoa_place = place.map(|r| preview::to_cocoa(mtm, r));
    let mouse = NSEvent::mouseLocation();
    let anchor = cocoa_place.map_or(mouse, geometry::center);
    let Some(screen) =
        screens.iter().find(|s| geometry::contains(s.frame(), anchor)).or_else(|| NSScreen::mainScreen(mtm))
    else {
        return;
    };

    let view_ivars =
        PinIvars { image, scale, zoom: Cell::new(1.0), translucent: Cell::new(false), close_pill: OnceCell::new() };
    let view = PinView::alloc(mtm).set_ivars(view_ivars);
    let view: Retained<PinView> = unsafe { msg_send![super(view), initWithFrame: NSRect::ZERO] };
    let size = view.size_on(screen.backingScaleFactor());
    let origin = match cocoa_place {
        // Top left corner where it was in the captured area.
        Some(r) => NSPoint::new(r.origin.x, r.origin.y + r.size.height - size.height),
        None => {
            let visible = screen.visibleFrame();
            NSPoint::new(
                visible.origin.x + (visible.size.width - size.width) / 2.0,
                visible.origin.y + (visible.size.height - size.height) / 2.0,
            )
        }
    };
    let frame = NSRect::new(origin, size);

    let panel: Retained<PinPanel> = unsafe {
        msg_send![
            PinPanel::alloc(mtm),
            initWithContentRect: frame,
            styleMask: NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
            backing: NSBackingStoreType::Buffered,
            defer: false,
        ]
    };
    preview::configure_floating(&panel);
    // A click on a pinned screenshot makes it key, otherwise Esc and ⌘C would not reach it.
    panel.setBecomesKeyOnlyIfNeeded(false);
    view.setFrame(NSRect::new(NSPoint::ZERO, size));
    let tracking = unsafe {
        NSTrackingArea::initWithRect_options_owner_userInfo(
            NSTrackingArea::alloc(),
            NSRect::ZERO,
            NSTrackingAreaOptions::MouseEnteredAndExited
                | NSTrackingAreaOptions::ActiveAlways
                | NSTrackingAreaOptions::InVisibleRect,
            Some(&view),
            None,
        )
    };
    view.addTrackingArea(&tracking);
    if size.width >= CLOSE_SIZE + 2.0 * CLOSE_INSET && size.height >= CLOSE_SIZE + 2.0 * CLOSE_INSET {
        let icon = assets::icon(assets::X, 12.0).unwrap_or_default();
        let close_btn =
            unsafe { NSButton::buttonWithImage_target_action(&icon, Some(&view), Some(sel!(closePin:)), mtm) };
        close_btn.setBordered(false);
        close_btn.setContentTintColor(Some(&NSColor::labelColor()));
        glass::describe(&close_btn, "Close", "Close (Esc)");
        let close_frame = NSRect::new(
            NSPoint::new(CLOSE_INSET, size.height - CLOSE_SIZE - CLOSE_INSET),
            NSSize::new(CLOSE_SIZE, CLOSE_SIZE),
        );
        let pill = glass::surface(mtm, close_frame, CLOSE_SIZE / 2.0, true, false, &close_btn);
        pill.setAlphaValue(0.0);
        pill.setHidden(true);
        pill.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinYMargin);
        view.addSubview(&pill);
        let _ = view.ivars().close_pill.set(pill);
    }
    panel.setContentView(Some(&view));
    panel.makeFirstResponder(Some(&view));
    panel.orderFrontRegardless();
    PINS.with_borrow_mut(|pins| pins.push(panel));
}

/// Where the last screenshot is stored for "Pin Last Screenshot".
fn last_path() -> PathBuf {
    std::env::temp_dir().join("Kadro").join("last.png")
}

/// Stores the last screenshot on disk rather than in memory, so an idle Kadro does not hold tens of megabytes.
pub fn remember(image: &CGImage, scale: f64, png: Option<&[u8]>) {
    // The clipboard PNG is ready, no need to encode it twice.
    let Some(bytes) = png.map(Cow::Borrowed).or_else(|| output::encode_png(image, scale).map(Cow::Owned)) else {
        return;
    };
    let path = last_path();
    let written = path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| std::fs::write(&path, bytes));
    if let Err(err) = written {
        eprintln!("kadro: failed to remember last screenshot: {err}");
    }
}

/// Deletes the stored last screenshot. Otherwise a copy of the screen would stay in the temporary folder after quitting.
pub fn forget_last() {
    let _ = std::fs::remove_file(last_path());
}

pub fn remember_place(shot: Shot) {
    LAST_SHOT.set(Some(shot));
}

/// Where and how the last screenshot was taken, if there was one in this launch.
pub fn last_shot() -> Option<Shot> {
    LAST_SHOT.with_borrow(Clone::clone)
}

/// Pins the last screenshot. If there are no screenshots yet, only beeps.
pub fn pin_last(mtm: MainThreadMarker) {
    match load_last() {
        Some((image, scale)) => {
            let place = LAST_SHOT.with_borrow(|shot| shot.as_ref().map(|s| s.global_rect));
            open(mtm, image, scale, place);
        }
        None => NSBeep(),
    }
}

pub fn load_last() -> Option<(CFRetained<CGImage>, f64)> {
    output::decode(&std::fs::read(last_path()).ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_graphics::{CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace, CGImageAlphaInfo};

    #[test]
    fn last_screenshot_keeps_its_retina_scale_through_the_file() {
        let space = CGColorSpace::new_device_rgb();
        let context = unsafe {
            CGBitmapContextCreate(
                std::ptr::null_mut(),
                4,
                2,
                8,
                0,
                space.as_deref(),
                CGImageAlphaInfo::PremultipliedLast.0,
            )
        }
        .unwrap();
        let image = CGBitmapContextCreateImage(Some(&context)).unwrap();
        let png = output::encode_png(&image, 2.0).unwrap();
        let (decoded, scale) = output::decode(&png).unwrap();
        assert_eq!(scale, 2.0);
        assert_eq!((CGImage::width(Some(&decoded)), CGImage::height(Some(&decoded))), (4, 2));
    }
}
