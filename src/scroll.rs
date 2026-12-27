//! Scrolling capture: the selected area is captured frame by frame while it scrolls,
//! and the frames are stitched into one long screenshot.
//!
//! Automatic scrolling sends wheel events where the area is selected, and after each step
//! waits until the image stops changing. In manual mode the user scrolls, and Kadro
//! picks up every settled position. The session lives in `SESSION` until it finishes or is cancelled.

use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::NonNull;

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertSecondButtonReturn, NSApplication, NSBackingStoreType, NSBezierPath,
    NSButton, NSColor, NSPanel, NSResponder, NSScreenSaverWindowLevel, NSStackView, NSTextField, NSView, NSWindow,
    NSWindowCollectionBehavior, NSWindowStyleMask, NSWorkspace,
};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFRetained, CFString, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayBounds, CGEvent, CGEventTapLocation, CGImage, CGScrollEventUnit,
    CGWarpMouseCursorPosition,
};
use objc2_foundation::{
    NSArray, NSEdgeInsets, NSError, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, NSTimer, NSURL,
    ns_string,
};
use objc2_screen_capture_kit::{SCContentFilter, SCScreenshotManager, SCStreamConfiguration};

use crate::capture::{self, Kind, Shot};
use crate::settings::Settings;
use crate::stitch::{Frame, Push, Stitcher};
use crate::{glass, output, preview};

const ACCESSIBILITY_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";
/// Pause after a scroll step and between checks whether the image has settled.
const SETTLE_SECONDS: f64 = 0.12;
/// How many times to check whether the image has settled before taking the frame as is.
const SETTLE_TRIES: u32 = 8;
/// How often to capture a frame in manual mode.
const MANUAL_SECONDS: f64 = 0.15;
/// Largest offset of one wheel event in points. A large step is split into several events.
const WHEEL_STEP: f64 = 60.0;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
}

thread_local! {
    static SESSION: RefCell<Option<Session>> = const { RefCell::new(None) };
    static CONTROLLER: RefCell<Option<Retained<Controller>>> = const { RefCell::new(None) };
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Down,
    Up,
    Manual,
}

struct Session {
    /// Area in global CG points.
    area: CGRect,
    scale: f64,
    app: String,
    filter: Retained<SCContentFilter>,
    config: Retained<SCStreamConfiguration>,
    mode: Option<Mode>,
    stitcher: Option<Stitcher>,
    /// Last captured frame, to tell whether the image has settled.
    previous: Option<Frame>,
    tries: u32,
    limit: usize,
    hud: Retained<NSPanel>,
    hud_surface: Retained<NSView>,
    hud_row: Retained<NSStackView>,
    border: Retained<NSWindow>,
    status: Retained<NSTextField>,
    start_buttons: Vec<Retained<NSButton>>,
    done: Retained<NSButton>,
    timer: Option<Retained<NSTimer>>,
}

define_class!(
    /// Buttons of the scroll control window.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    struct Controller;

    impl Controller {
        #[unsafe(method(scrollDown:))]
        fn scroll_down(&self, _sender: Option<&AnyObject>) {
            begin(self.mtm(), Mode::Down);
        }

        #[unsafe(method(scrollUp:))]
        fn scroll_up(&self, _sender: Option<&AnyObject>) {
            begin(self.mtm(), Mode::Up);
        }

        #[unsafe(method(scrollManually:))]
        fn scroll_manually(&self, _sender: Option<&AnyObject>) {
            begin(self.mtm(), Mode::Manual);
        }

        #[unsafe(method(finishScrolling:))]
        fn finish_scrolling(&self, _sender: Option<&AnyObject>) {
            finish();
        }

        #[unsafe(method(cancelScrolling:))]
        fn cancel_scrolling(&self, _sender: Option<&AnyObject>) {
            output::cancel_mcp_capture();
            close();
        }
    }

    unsafe impl NSObjectProtocol for Controller {}
);

define_class!(
    /// Borderless control window that still accepts the keyboard: Return and Esc.
    #[unsafe(super(NSPanel, NSWindow, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    struct HudPanel;

    impl HudPanel {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            true
        }
    }
);

define_class!(
    /// Dashed frame around the scrolled area. The mouse passes through it.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    struct BorderView;

    impl BorderView {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            let bounds = self.bounds();
            let rect = NSRect::new(
                NSPoint::new(bounds.origin.x + 1.5, bounds.origin.y + 1.5),
                NSSize::new(bounds.size.width - 3.0, bounds.size.height - 3.0),
            );
            let border = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rect, 4.0, 4.0);
            // Dark outer halo keeps the dashed accent frame readable over light or matching surfaces.
            border.setLineWidth(3.0);
            NSColor::colorWithWhite_alpha(0.0, 0.38).setStroke();
            border.stroke();
            border.setLineWidth(2.0);
            let dash = [6.0, 4.0];
            // SAFETY: the two-length array lives until the end of the call.
            unsafe { border.setLineDash_count_phase(dash.as_ptr(), 2, 0.0) };
            NSColor::controlAccentColor().setStroke();
            border.stroke();
        }
    }
);

/// Whether a scrolling capture session is currently open.
pub fn is_active() -> bool {
    SESSION.with_borrow(Option::is_some)
}

/// Cancels any open scrolling capture session. Must run on the main thread.
pub fn cancel_active() {
    if is_active() {
        output::cancel_mcp_capture();
        close();
    }
}

/// Starts a session for `rect` in points from the display top left corner: shows the frame
/// and the direction buttons.
pub fn start(display: CGDirectDisplayID, rect: CGRect, app: String) {
    capture::with_content(move |content| {
        let Some(found) = unsafe { content.displays() }.iter().find(|d| unsafe { d.displayID() } == display) else {
            eprintln!("kadro: display to capture is gone");
            output::fail_mcp_capture("The target display is no longer available");
            return;
        };
        let filter = capture::display_filter(content, &found);
        let scale = f64::from(unsafe { filter.pointPixelScale() });
        let config = unsafe { SCStreamConfiguration::new() };
        unsafe {
            config.setSourceRect(rect);
            config.setShowsCursor(false);
        }
        capture::set_output_size(&config, rect.size, scale);
        let origin = CGDisplayBounds(display).origin;
        let area = CGRect::new(CGPoint::new(origin.x + rect.origin.x, origin.y + rect.origin.y), rect.size);
        let app = app.clone();
        // The filter and configuration are created once and then used only on the main thread.
        let parts = Sendable((filter, config));
        DispatchQueue::main().exec_async(move || {
            let Some(mtm) = MainThreadMarker::new() else { return };
            let (filter, config) = parts.into_inner();
            open(mtm, area, scale, app, filter, config);
        });
    });
}

/// Wrapper to pass ScreenCaptureKit objects to the main thread, where they are used.
struct Sendable<T>(T);
// SAFETY: the objects are created in the ScreenCaptureKit handler and then used only on the main thread.
unsafe impl<T> Send for Sendable<T> {}

impl<T> Sendable<T> {
    /// A method rather than field destructuring: the closure captures the whole wrapper, not its non-Send field.
    fn into_inner(self) -> T {
        self.0
    }
}

fn open(
    mtm: MainThreadMarker,
    area: CGRect,
    scale: f64,
    app: String,
    filter: Retained<SCContentFilter>,
    config: Retained<SCStreamConfiguration>,
) {
    close();
    let controller: Retained<Controller> = unsafe { msg_send![Controller::alloc(mtm), init] };
    let button = |title: &str, action: Sel, key: &str| {
        let button = unsafe {
            NSButton::buttonWithTitle_target_action(&NSString::from_str(title), Some(&controller), Some(action), mtm)
        };
        button.setKeyEquivalent(&NSString::from_str(key));
        button
    };
    let scroll_down = button("Scroll Down", sel!(scrollDown:), "\r");
    glass::set_primary_button(&scroll_down);
    let start_buttons =
        vec![scroll_down, button("Scroll Up", sel!(scrollUp:), ""), button("Scroll Myself", sel!(scrollManually:), "")];
    let done = button("Done", sel!(finishScrolling:), "");
    glass::set_primary_button(&done);
    done.setHidden(true);
    let cancel = button("Cancel", sel!(cancelScrolling:), "\u{1b}");
    let status = NSTextField::labelWithString(ns_string!("Choose how to scroll"), mtm);
    status.setFont(Some(&glass::tabular_font(13.0)));
    status.setTextColor(Some(&NSColor::labelColor()));
    let mut views: Vec<Retained<NSView>> = vec![Retained::into_super(Retained::into_super(status.clone()))];
    views.extend(start_buttons.iter().map(|b| Retained::into_super(Retained::into_super(b.clone()))));
    views.push(Retained::into_super(Retained::into_super(done.clone())));
    views.push(Retained::into_super(Retained::into_super(cancel)));
    let row = NSStackView::stackViewWithViews(&NSArray::from_retained_slice(&views), mtm);
    row.setSpacing(8.0);
    row.setEdgeInsets(NSEdgeInsets { top: 8.0, left: 16.0, bottom: 8.0, right: 14.0 });
    let size = row.fittingSize();

    // The control capsule goes below the area, or inside it at the bottom edge if there is no room below.
    let cocoa = preview::to_cocoa(mtm, area);
    let frame = hud_frame(cocoa, size);
    let hud: Retained<HudPanel> = unsafe {
        msg_send![
            HudPanel::alloc(mtm),
            initWithContentRect: frame,
            styleMask: NSWindowStyleMask::Borderless,
            backing: NSBackingStoreType::Buffered,
            defer: false,
        ]
    };
    let hud: Retained<NSPanel> = Retained::into_super(hud);
    unsafe { hud.setReleasedWhenClosed(false) };
    // By default the panel hides when Kadro is inactive, and the scrolled app may take focus.
    hud.setHidesOnDeactivate(false);
    hud.setLevel(NSScreenSaverWindowLevel);
    hud.setOpaque(false);
    hud.setHasShadow(true);
    hud.setBackgroundColor(Some(&NSColor::clearColor()));
    hud.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
    let hud_surface = glass::surface(mtm, NSRect::new(NSPoint::ZERO, size), size.height / 2.0, true, true, &row);
    hud.setContentView(Some(&hud_surface));

    let frame = NSRect::new(
        NSPoint::new(cocoa.origin.x - 3.0, cocoa.origin.y - 3.0),
        NSSize::new(cocoa.size.width + 6.0, cocoa.size.height + 6.0),
    );
    let border: Retained<NSWindow> = unsafe {
        msg_send![
            NSWindow::alloc(mtm),
            initWithContentRect: frame,
            styleMask: NSWindowStyleMask::Borderless,
            backing: NSBackingStoreType::Buffered,
            defer: false,
        ]
    };
    unsafe { border.setReleasedWhenClosed(false) };
    border.setLevel(NSScreenSaverWindowLevel);
    border.setOpaque(false);
    border.setHasShadow(false);
    border.setIgnoresMouseEvents(true);
    border.setBackgroundColor(Some(&NSColor::clearColor()));
    let view: Retained<BorderView> =
        unsafe { msg_send![BorderView::alloc(mtm), initWithFrame: NSRect::new(NSPoint::ZERO, frame.size)] };
    border.setContentView(Some(&view));
    border.orderFrontRegardless();

    NSApplication::sharedApplication(mtm).activate();
    hud.makeKeyAndOrderFront(None);
    CONTROLLER.set(Some(controller));
    let limit = Settings::load().scroll_limit.pixels();
    SESSION.set(Some(Session {
        area,
        scale,
        app,
        filter,
        config,
        mode: None,
        stitcher: None,
        previous: None,
        tries: 0,
        limit,
        hud,
        hud_surface,
        hud_row: row,
        border,
        status,
        start_buttons,
        done,
        timer: None,
    }));
}

fn hud_frame(cocoa: NSRect, size: NSSize) -> NSRect {
    let below = cocoa.origin.y - size.height - 12.0;
    let y = if below > 12.0 { below } else { cocoa.origin.y + 12.0 };
    let x = cocoa.origin.x + (cocoa.size.width - size.width) / 2.0;
    NSRect::new(NSPoint::new(x, y), size)
}

/// Refits and re-centers the Liquid Glass HUD capsule when buttons or status text change.
fn refit_hud(mtm: MainThreadMarker, session: &Session) {
    let size = session.hud_row.fittingSize();
    let frame = hud_frame(preview::to_cocoa(mtm, session.area), size);
    session.hud.setFrame_display(frame, true);
    session.hud_surface.setFrame(NSRect::new(NSPoint::ZERO, size));
    glass::set_corner_radius(&session.hud_surface, size.height / 2.0);
}

/// Starts scrolling in the chosen mode. Automatic mode needs Accessibility permission.
fn begin(mtm: MainThreadMarker, mode: Mode) {
    if mode != Mode::Manual && !trusted() {
        match explain_accessibility(mtm) {
            Some(Mode::Manual) => return begin(mtm, Mode::Manual),
            _ => return,
        }
    }
    with_session(|session| {
        session.mode = Some(mode);
        for button in &session.start_buttons {
            button.setHidden(true);
        }
        session.done.setHidden(false);
        session.done.setKeyEquivalent(ns_string!("\r"));
        let hint = if mode == Mode::Manual { "Scroll slowly, then press Return" } else { "Scrolling… Esc stops" };
        session.status.setStringValue(&NSString::from_str(hint));
        refit_hud(mtm, session);
    });
    grab();
}

fn with_session<R>(f: impl FnOnce(&mut Session) -> R) -> Option<R> {
    SESSION.with_borrow_mut(|session| session.as_mut().map(f))
}

/// Captures a frame of the area. The result arrives on the main thread in `received`.
fn grab() {
    let Some((filter, config)) = with_session(|s| (s.filter.clone(), s.config.clone())) else { return };
    let handler = RcBlock::new(move |image: *mut CGImage, error: *mut NSError| {
        let frame = unsafe { image.as_ref() }.and_then(Frame::from_image);
        if frame.is_none() {
            capture::report(error);
        }
        DispatchQueue::main().exec_async(move || received(frame));
    });
    unsafe {
        SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(&filter, &config, Some(&handler));
    }
}

/// Next frame. It is stitched only once the image stops changing.
fn received(frame: Option<Frame>) {
    let Some(frame) = frame else {
        output::fail_mcp_capture("Scrolling frame capture failed");
        return close();
    };
    let Some(mode) = with_session(|s| s.mode).flatten() else { return };
    let frame = if mode == Mode::Up { frame.flipped() } else { frame };
    let next = with_session(|session| {
        let settled = session.previous.as_ref().is_some_and(|p| p.pixels == frame.pixels);
        let first = session.stitcher.is_none();
        session.tries += 1;
        let ready = first || settled || (mode != Mode::Manual && session.tries >= SETTLE_TRIES);
        if !ready {
            session.previous = Some(frame);
            return Next::Wait;
        }
        session.tries = 0;
        session.previous = Some(frame.clone());
        let Some(stitcher) = session.stitcher.as_mut() else {
            session.stitcher = Some(Stitcher::new(&frame));
            return session.stepped(mode);
        };
        let expected = (session.area.size.height * Settings::load().scroll_speed.step() * session.scale) as usize;
        let hint = (mode != Mode::Manual).then_some(expected);
        let pushed = stitcher.push(&frame, hint);
        let height = stitcher.height();
        session.status.setStringValue(&NSString::from_str(&format!("{height} px")));
        if let Some(mtm) = MainThreadMarker::new() {
            refit_hud(mtm, session);
        }
        match pushed {
            _ if height >= session.limit => Next::Finish,
            Push::Added(_) => session.stepped(mode),
            // Automatic scrolling hit the end or lost the page.
            Push::Same | Push::Lost if mode != Mode::Manual => Next::Finish,
            Push::Same | Push::Lost => Next::Wait,
        }
    });
    match (next, mode) {
        (Some(Next::Finish), _) => finish(),
        (Some(Next::Step), Mode::Down | Mode::Up) => {
            scroll(mode);
            later(SETTLE_SECONDS);
        }
        (Some(Next::Wait), Mode::Down | Mode::Up) => later(SETTLE_SECONDS),
        (Some(_), Mode::Manual) => later(MANUAL_SECONDS),
        (None, _) => {}
    }
}

enum Next {
    Step,
    Wait,
    Finish,
}

impl Session {
    /// Right after a scroll step the first frame may still be stale, so only the second identical
    /// frame in a row counts as settled.
    fn stepped(&mut self, mode: Mode) -> Next {
        if mode != Mode::Manual {
            self.previous = None;
        }
        Next::Step
    }
}

fn later(seconds: f64) {
    let block = RcBlock::new(|_timer: NonNull<NSTimer>| grab());
    let timer = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(seconds, false, &block) };
    with_session(|session| session.timer = Some(timer));
}

/// Scrolls the area by one step. The cursor is moved to its middle, that is where macOS sends the wheel.
fn scroll(mode: Mode) {
    let Some(area) = with_session(|s| s.area) else { return };
    let settings = Settings::load();
    let center = CGPoint::new(area.origin.x + area.size.width / 2.0, area.origin.y + area.size.height / 2.0);
    let _ = CGWarpMouseCursorPosition(center);
    // A negative wheel delta reveals what is below.
    let direction = if (mode == Mode::Down) != settings.scroll_reverse { -1.0 } else { 1.0 };
    let mut left = area.size.height * settings.scroll_speed.step();
    while left > 0.0 {
        let step = left.min(WHEEL_STEP);
        left -= step;
        if let Some(event) =
            CGEvent::new_scroll_wheel_event2(None, CGScrollEventUnit::Pixel, 1, (direction * step) as i32, 0, 0)
        {
            CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
        }
    }
}

/// Delivers the stitched screenshot like a regular area screenshot.
fn finish() {
    let Some(result) = with_session(|session| {
        let flipped = session.mode == Some(Mode::Up);
        let image = session.stitcher.as_ref().and_then(|s| s.image(flipped));
        (image, session.scale, session.area, session.app.clone())
    }) else {
        return;
    };
    close();
    let (Some(image), scale, area, app) = result else {
        output::cancel_mcp_capture();
        return;
    };
    let height = CGImage::height(Some(&image)) as f64 / scale;
    let shot =
        Shot { kind: Kind::Region, global_rect: CGRect::new(area.origin, CGSize::new(area.size.width, height)), app };
    output::in_background(move || output::deliver(&image, scale, &shot));
}

/// Closes the session windows without a screenshot.
fn close() {
    if let Some(session) = SESSION.take() {
        if let Some(timer) = session.timer {
            timer.invalidate();
        }
        session.hud.orderOut(None);
        session.border.orderOut(None);
    }
    CONTROLLER.take();
}

/// Whether Kadro has Accessibility permission. Without it macOS drops wheel events.
pub fn is_trusted() -> bool {
    trusted()
}

/// Whether Kadro has Accessibility permission. Without it macOS drops wheel events.
fn trusted() -> bool {
    let key = CFString::from_static_str("AXTrustedCheckOptionPrompt");
    let options = CFDictionary::<CFString, CFBoolean>::from_slices(&[&*key], &[CFBoolean::new(false)]);
    // SAFETY: the dictionary lives until the end of the call, the function only reads it.
    unsafe { AXIsProcessTrustedWithOptions(CFRetained::as_ptr(&options).as_ptr().cast()) }
}

/// Explains why Accessibility permission is needed. Returns manual mode if the user picks it.
fn explain_accessibility(mtm: MainThreadMarker) -> Option<Mode> {
    let alert = NSAlert::new(mtm);
    alert.setMessageText(ns_string!("Kadro needs Accessibility access to scroll"));
    alert.setInformativeText(ns_string!(
        "Turn on Kadro in System Settings → Privacy & Security → Accessibility, then try again. You can also scroll yourself while Kadro captures."
    ));
    alert.addButtonWithTitle(ns_string!("Open System Settings"));
    alert.addButtonWithTitle(ns_string!("Scroll Myself"));
    alert.addButtonWithTitle(ns_string!("Cancel"));
    NSApplication::sharedApplication(mtm).activate();
    let response = alert.runModal();
    if response == NSAlertFirstButtonReturn {
        // The system prompt adds Kadro to the list, the user only has to turn the switch on.
        let key = CFString::from_static_str("AXTrustedCheckOptionPrompt");
        let options = CFDictionary::<CFString, CFBoolean>::from_slices(&[&*key], &[CFBoolean::new(true)]);
        // SAFETY: the dictionary lives until the end of the call, the function only reads it.
        unsafe { AXIsProcessTrustedWithOptions(CFRetained::as_ptr(&options).as_ptr().cast()) };
        if let Some(url) = NSURL::URLWithString(ns_string!(ACCESSIBILITY_SETTINGS_URL)) {
            NSWorkspace::sharedWorkspace().openURL(&url);
        }
        None
    } else if response == NSAlertSecondButtonReturn {
        Some(Mode::Manual)
    } else {
        None
    }
}
