//! Screenshot preview in the screen corner, and confirmations when the preview is off.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::ptr::NonNull;

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, ProtocolObject, Sel};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSBackingStoreType, NSBezierPath, NSButton, NSColor, NSDragOperation, NSDraggingContext, NSDraggingItem,
    NSDraggingSession, NSDraggingSource, NSEvent, NSEventMask, NSFloatingWindowLevel, NSGraphicsContext, NSImage,
    NSImageView, NSPanel, NSResponder, NSScreen, NSStackView, NSTextField, NSTrackingArea, NSTrackingAreaOptions,
    NSView, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{CGContext, CGImage};
use objc2_foundation::{
    NSArray, NSBundle, NSEdgeInsets, NSError, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, NSTimer,
    NSURL,
};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNMutableNotificationContent, UNNotificationRequest, UNUserNotificationCenter,
};

use crate::capture::Shot;
use crate::output::{self, in_background};
use crate::settings::{Confirmation, PreviewHiding, Settings};
use crate::{assets, editor, geometry, glass, pin, recognize, settings, upload};

/// Largest thumbnail size in points.
const MAX_SIZE: NSSize = NSSize::new(240.0, 176.0);
const MARGIN: f64 = 16.0;
const BUTTON_SIZE: f64 = 28.0;
const CLOSE_SIZE: f64 = 24.0;
/// Capsule padding inside the bottom glass action bar.
const BAR_PAD_X: f64 = 6.0;
const BAR_PAD_Y: f64 = 4.0;
/// Overlay inset from the thumbnail edge.
const INSET: f64 = 8.0;
const BUTTON_GAP: f64 = 4.0;
const AUTO_HIDE_SECONDS: f64 = 6.0;
const POPUP_SECONDS: f64 = 1.6;
/// How many points the mouse has to move for a click to become a drag.
const DRAG_THRESHOLD: f64 = 4.0;

thread_local! {
    static CURRENT: RefCell<Option<Preview>> = const { RefCell::new(None) };
    static POPUP: RefCell<Option<Retained<NSPanel>>> = const { RefCell::new(None) };
    // Closed windows live until the end of the current event, they must not be freed mid-handler.
    static RETIRED: RefCell<Vec<Retained<NSPanel>>> = const { RefCell::new(Vec::new()) };
}

struct Preview {
    panel: Retained<NSPanel>,
    view: Retained<ThumbnailView>,
    monitor: Option<Retained<AnyObject>>,
}

/// Why the preview closes.
#[derive(Clone, Copy, PartialEq)]
enum Dismissal {
    /// The user closed it or already did something with the screenshot.
    Done,
    /// The preview went away on its own: on a timer, a click outside or a new screenshot.
    Expired,
}

struct ThumbnailIvars {
    image: CFRetained<CGImage>,
    /// Where the screenshot is drawn. A narrow or short screenshot gets dark margins for the buttons.
    image_rect: NSRect,
    scale: f64,
    shot: Shot,
    /// The screenshot was already copied, saved or dragged.
    handled: Cell<bool>,
    auto_hide: bool,
    hovered: Cell<bool>,
    press: Cell<Option<NSPoint>>,
    overlays: RefCell<Vec<Retained<NSView>>>,
    timer: RefCell<Option<Retained<NSTimer>>>,
}

define_class!(
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ThumbnailIvars]
    struct ThumbnailView;

    impl ThumbnailView {
        // The panel does not activate Kadro, so the very first click must reach the view.
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            let bounds = self.bounds();
            let shape = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(bounds, 12.0, 12.0);
            NSGraphicsContext::saveGraphicsState_class();
            shape.addClip();
            NSColor::colorWithWhite_alpha(0.11, 0.96).setFill();
            shape.fill();
            if let Some(context) = NSGraphicsContext::currentContext().map(|c| c.CGContext()) {
                CGContext::draw_image(Some(&context), self.ivars().image_rect, Some(&self.ivars().image));
            }
            // Gentle scrim on hover keeps focus on the Liquid Glass controls without hiding the shot.
            if self.ivars().hovered.get() {
                NSColor::colorWithWhite_alpha(0.0, 0.14).setFill();
                shape.fill();
            }
            NSGraphicsContext::restoreGraphicsState_class();
            NSColor::colorWithWhite_alpha(1.0, 0.28).setStroke();
            shape.setLineWidth(1.0);
            shape.stroke();
        }

        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, _event: &NSEvent) {
            self.set_overlays_visible(true);
            self.cancel_timer();
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            self.set_overlays_visible(false);
            self.schedule_hide();
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            if event.clickCount() == 2 {
                self.ivars().press.set(None);
                self.open_editor();
                return;
            }
            self.ivars().press.set(Some(event.locationInWindow()));
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            let Some(press) = self.ivars().press.get() else { return };
            let point = event.locationInWindow();
            if (point.x - press.x).hypot(point.y - press.y) >= DRAG_THRESHOLD {
                self.ivars().press.set(None);
                self.start_drag(event);
            }
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, _event: &NSEvent) {
            self.ivars().press.set(None);
        }

        #[unsafe(method(copyImage:))]
        fn copy_image(&self, _sender: Option<&AnyObject>) {
            output::copy_in_background(self.ivars().image.clone(), self.ivars().scale);
            self.ivars().handled.set(true);
            dismiss(Dismissal::Done);
        }

        #[unsafe(method(saveImage:))]
        fn save_image(&self, _sender: Option<&AnyObject>) {
            let (image, scale, shot) = (self.ivars().image.clone(), self.ivars().scale, self.ivars().shot.clone());
            in_background(move || {
                if let Err(err) = output::save(&Settings::load().directory, &image, scale, Some(&shot), None) {
                    eprintln!("kadro: failed to save screenshot: {err}");
                }
            });
            self.ivars().handled.set(true);
            dismiss(Dismissal::Done);
        }

        #[unsafe(method(editImage:))]
        fn edit_image(&self, _sender: Option<&AnyObject>) {
            self.open_editor();
        }

        // Recognized text goes to the clipboard, the screenshot stays in the preview.
        #[unsafe(method(recognizeText:))]
        fn recognize_text(&self, _sender: Option<&AnyObject>) {
            recognize::recognize_and_show(self.ivars().image.clone());
        }

        // The link goes to the clipboard when the upload finishes, and the screenshot counts as sent.
        #[unsafe(method(uploadImage:))]
        fn upload_image(&self, _sender: Option<&AnyObject>) {
            let ivars = self.ivars();
            upload::upload(self.mtm(), ivars.image.clone(), ivars.scale, Some(ivars.shot.clone()));
            ivars.handled.set(true);
            dismiss(Dismissal::Done);
        }

        #[unsafe(method(pinImage:))]
        fn pin_image(&self, _sender: Option<&AnyObject>) {
            let ivars = self.ivars();
            pin::open(self.mtm(), ivars.image.clone(), ivars.scale, Some(ivars.shot.global_rect));
            ivars.handled.set(true);
            dismiss(Dismissal::Done);
        }

        #[unsafe(method(closePreview:))]
        fn close_preview(&self, _sender: Option<&AnyObject>) {
            dismiss(Dismissal::Done);
        }
    }

    unsafe impl NSObjectProtocol for ThumbnailView {}

    unsafe impl NSDraggingSource for ThumbnailView {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn source_operation_mask(&self, _session: &NSDraggingSession, _context: NSDraggingContext) -> NSDragOperation {
            NSDragOperation::Copy
        }

        // A screenshot dropped somewhere counts as used, and the preview is no longer needed.
        #[unsafe(method(draggingSession:endedAtPoint:operation:))]
        fn drag_ended(&self, _session: &NSDraggingSession, _point: NSPoint, operation: NSDragOperation) {
            if operation != NSDragOperation::None {
                self.ivars().handled.set(true);
                dismiss(Dismissal::Done);
            }
        }
    }
);

impl ThumbnailView {
    fn new(mtm: MainThreadMarker, size: NSSize, row: Vec<(&[u8], Sel, &str)>, ivars: ThumbnailIvars) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ivars);
        let this: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: NSRect::new(NSPoint::ZERO, size)] };

        let options = NSTrackingAreaOptions::MouseEnteredAndExited
            | NSTrackingAreaOptions::ActiveAlways
            | NSTrackingAreaOptions::InVisibleRect;
        let area = unsafe {
            NSTrackingArea::initWithRect_options_owner_userInfo(
                NSTrackingArea::alloc(),
                NSRect::ZERO,
                options,
                Some(&this),
                None,
            )
        };
        this.addTrackingArea(&area);

        // Top-left Liquid Glass circular close pill.
        let close_btn = this.icon_button(mtm, assets::X, 13.0, sel!(closePreview:), "Close", CLOSE_SIZE);
        let close_frame =
            NSRect::new(NSPoint::new(INSET, size.height - CLOSE_SIZE - INSET), NSSize::new(CLOSE_SIZE, CLOSE_SIZE));
        let close_pill = glass::surface(mtm, close_frame, CLOSE_SIZE / 2.0, true, false, &close_btn);
        close_pill.setAlphaValue(0.0);
        close_pill.setHidden(true);
        this.addSubview(&close_pill);

        // Bottom floating Liquid Glass capsule with action buttons.
        let buttons: Vec<Retained<NSView>> = row
            .into_iter()
            .map(|(icon, action, title)| {
                let button = this.icon_button(mtm, icon, 15.0, action, title, BUTTON_SIZE);
                button.into_super().into_super()
            })
            .collect();
        let stack = NSStackView::stackViewWithViews(&NSArray::from_retained_slice(&buttons), mtm);
        stack.setSpacing(BUTTON_GAP);
        stack.setEdgeInsets(NSEdgeInsets { top: BAR_PAD_Y, left: BAR_PAD_X, bottom: BAR_PAD_Y, right: BAR_PAD_X });
        let bar_size = NSSize::new(bar_width(buttons.len()), bar_height());
        let bar_frame = NSRect::new(NSPoint::new((size.width - bar_size.width) / 2.0, INSET), bar_size);
        let bar_pill = glass::surface(mtm, bar_frame, bar_size.height / 2.0, true, false, &stack);
        bar_pill.setAlphaValue(0.0);
        bar_pill.setHidden(true);
        this.addSubview(&bar_pill);

        *this.ivars().overlays.borrow_mut() = vec![close_pill, bar_pill];
        this
    }

    fn icon_button(
        &self,
        mtm: MainThreadMarker,
        icon: &[u8],
        icon_size: f64,
        action: Sel,
        title: &str,
        side: f64,
    ) -> Retained<NSButton> {
        let image = assets::icon(icon, icon_size).unwrap_or_default();
        let button = unsafe { NSButton::buttonWithImage_target_action(&image, Some(self), Some(action), mtm) };
        button.setBordered(false);
        button.setContentTintColor(Some(&NSColor::labelColor()));
        button.widthAnchor().constraintEqualToConstant(side).setActive(true);
        button.heightAnchor().constraintEqualToConstant(side).setActive(true);
        glass::describe(&button, title, title);
        button
    }

    fn set_overlays_visible(&self, visible: bool) {
        self.ivars().hovered.set(visible);
        for overlay in self.ivars().overlays.borrow().iter() {
            glass::set_visible(overlay, visible, 0.14, 0.10);
        }
        self.setNeedsDisplay(true);
    }

    fn open_editor(&self) {
        let ivars = self.ivars();
        editor::open(self.mtm(), ivars.image.clone(), ivars.scale, Some(ivars.shot.clone()), "Screenshot");
        // The editor takes care of the screenshot from here.
        ivars.handled.set(true);
        dismiss(Dismissal::Done);
    }

    /// Hides the preview after a few seconds without hover, if auto hide is on.
    fn schedule_hide(&self) {
        if !self.ivars().auto_hide {
            return;
        }
        self.cancel_timer();
        let fire = RcBlock::new(|_timer: NonNull<NSTimer>| dismiss(Dismissal::Expired));
        let timer = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(AUTO_HIDE_SECONDS, false, &fire) };
        *self.ivars().timer.borrow_mut() = Some(timer);
    }

    fn cancel_timer(&self) {
        if let Some(timer) = self.ivars().timer.borrow_mut().take() {
            timer.invalidate();
        }
    }

    /// Drags the screenshot as a file. The file is written to a temporary folder when the drag starts.
    fn start_drag(&self, event: &NSEvent) {
        let ivars = self.ivars();
        let directory = std::env::temp_dir().join("Kadro").join("Drag");
        // The drop target has copied the previous file by now. Otherwise every drag would leave a full copy behind.
        let _ = std::fs::remove_dir_all(&directory);
        // ponytail: encoding runs on the main thread, on a 5K screenshot that is a noticeable pause at drag start.
        // If it gets in the way, write the file in the background right after the preview is shown.
        let path = match output::save_unindexed(&directory, &ivars.image, ivars.scale, Some(&ivars.shot), None) {
            Ok(path) => path,
            Err(err) => return eprintln!("kadro: failed to prepare dragged file: {err}"),
        };
        let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
        let item = NSDraggingItem::initWithPasteboardWriter(NSDraggingItem::alloc(), ProtocolObject::from_ref(&*url));
        let thumbnail = NSImage::initWithCGImage_size(NSImage::alloc(), &ivars.image, self.bounds().size);
        unsafe { item.setDraggingFrame_contents(self.bounds(), Some(&thumbnail)) };
        self.beginDraggingSessionWithItems_event_source(
            &NSArray::from_retained_slice(&[item]),
            event,
            ProtocolObject::from_ref(self),
        );
    }
}

/// Shows the screenshot preview in the corner of the screen it was taken on. The previous preview goes away.
pub fn show(mtm: MainThreadMarker, image: CFRetained<CGImage>, scale: f64, shot: Shot, handled: bool) {
    dismiss(Dismissal::Expired);
    let auto_hide = Settings::load().preview_hiding == PreviewHiding::Auto;
    let image_size = fit(
        NSSize::new(CGImage::width(Some(&image)) as f64 / scale, CGImage::height(Some(&image)) as f64 / scale),
        MAX_SIZE,
    );
    let row = button_row();
    let size = frame_size(image_size, row.len());
    let image_rect = NSRect::new(
        NSPoint::new((size.width - image_size.width) / 2.0, (size.height - image_size.height) / 2.0),
        image_size,
    );
    let Some(screen) = screen_for(mtm, &shot) else {
        eprintln!("kadro: no display to show the preview on");
        // The screenshot does not vanish silently, same as when the preview closes.
        if !handled {
            output::copy_in_background(image, scale);
        }
        return;
    };
    let visible = screen.visibleFrame();
    let frame = NSRect::new(
        NSPoint::new(visible.origin.x + visible.size.width - size.width - MARGIN, visible.origin.y + MARGIN),
        size,
    );

    let panel = floating_panel(mtm, frame);
    let ivars = ThumbnailIvars {
        image,
        image_rect,
        scale,
        shot,
        handled: Cell::new(handled),
        auto_hide,
        hovered: Cell::new(false),
        press: Cell::new(None),
        overlays: RefCell::new(Vec::new()),
        timer: RefCell::new(None),
    };
    let view = ThumbnailView::new(mtm, size, row, ivars);
    panel.setContentView(Some(&view));
    panel.orderFrontRegardless();

    // A click in another app hides the preview. Clicks on the panel itself do not get here.
    let monitor = auto_hide
        .then(|| {
            let block = RcBlock::new(|_event: NonNull<NSEvent>| dismiss(Dismissal::Expired));
            NSEvent::addGlobalMonitorForEventsMatchingMask_handler(
                NSEventMask::LeftMouseDown | NSEventMask::RightMouseDown,
                &block,
            )
        })
        .flatten();
    view.schedule_hide();
    CURRENT.set(Some(Preview { panel, view, monitor }));
}

fn dismiss(reason: Dismissal) {
    let Some(preview) = CURRENT.take() else { return };
    if let Some(monitor) = &preview.monitor {
        unsafe { NSEvent::removeMonitor(monitor) };
    }
    preview.view.cancel_timer();
    preview.panel.orderOut(None);
    let ivars = preview.view.ivars();
    // The screenshot does not vanish silently: if nothing was done with it, it stays on the clipboard.
    if reason == Dismissal::Expired && !ivars.handled.get() {
        output::copy_in_background(ivars.image.clone(), ivars.scale);
    }
    retire(preview.panel);
}

/// Confirms copying and saving when the preview is off.
pub fn confirm(mtm: MainThreadMarker, copied: bool, saved: Option<&Path>, shot: &Shot) {
    let text = match (copied, saved.is_some()) {
        (true, true) => "Copied and saved",
        (true, false) => "Copied to clipboard",
        (false, true) => "Saved",
        (false, false) => return,
    };
    match Settings::load().confirmation {
        Confirmation::None => {}
        // Without a bundle the process has no identifier, and the notification center crashes on access.
        Confirmation::Notification if NSBundle::mainBundle().bundleIdentifier().is_some() => notify(text, saved),
        Confirmation::Notification | Confirmation::Popup => popup(mtm, text, shot),
    }
}

/// Short banner at the bottom of the screen with the screenshot.
fn popup(mtm: MainThreadMarker, text: &str, shot: &Shot) {
    if let Some(screen) = screen_for(mtm, shot) {
        popup_on(mtm, text, &screen);
    }
}

/// Short Liquid Glass confirmation banner at the bottom of the screen.
pub fn popup_on(mtm: MainThreadMarker, text: &str, screen: &NSScreen) {
    hide_popup();

    let icon = NSImageView::imageViewWithImage(&assets::icon(assets::CHECK, 15.0).unwrap_or_default(), mtm);
    icon.setContentTintColor(Some(&NSColor::systemGreenColor()));
    let label = NSTextField::labelWithString(&NSString::from_str(text), mtm);
    label.setFont(Some(&assets::semibold_font(13.0)));
    label.setTextColor(Some(&NSColor::labelColor()));
    let row = NSStackView::stackViewWithViews(
        &NSArray::from_retained_slice(&[icon.into_super().into_super(), label.into_super().into_super()]),
        mtm,
    );
    row.setSpacing(8.0);
    row.setEdgeInsets(NSEdgeInsets { top: 9.0, left: 16.0, bottom: 9.0, right: 16.0 });
    let panel_size = row.fittingSize();

    let visible = screen.visibleFrame();
    let frame = NSRect::new(
        NSPoint::new(visible.origin.x + (visible.size.width - panel_size.width) / 2.0, visible.origin.y + 72.0),
        panel_size,
    );
    let panel = floating_panel(mtm, frame);
    panel.setIgnoresMouseEvents(true);

    let surface =
        glass::surface(mtm, NSRect::new(NSPoint::ZERO, panel_size), panel_size.height / 2.0, false, true, &row);
    surface.setAlphaValue(0.0);
    panel.setContentView(Some(&surface));
    panel.orderFrontRegardless();
    glass::set_alpha(&surface, 1.0, 0.14);

    let fire = RcBlock::new(|_timer: NonNull<NSTimer>| hide_popup());
    unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(POPUP_SECONDS, false, &fire) };
    POPUP.set(Some(panel));
}

fn hide_popup() {
    if let Some(panel) = POPUP.take() {
        panel.orderOut(None);
        retire(panel);
    }
}

/// macOS notification. Permission is requested on the first notification, a denial just silences them.
fn notify(text: &str, saved: Option<&Path>) {
    let center = UNUserNotificationCenter::currentNotificationCenter();
    let content = UNMutableNotificationContent::new();
    content.setTitle(&NSString::from_str(text));
    if let Some(name) = saved.and_then(|path| path.file_name()) {
        content.setBody(&NSString::from_str(&name.to_string_lossy()));
    }
    let identifier = NSString::from_str(&format!("kadro-{}", std::process::id()));
    let request = UNNotificationRequest::requestWithIdentifier_content_trigger(&identifier, &content, None);
    let granted = RcBlock::new(move |granted: Bool, _error: *mut NSError| {
        if granted.as_bool() {
            UNUserNotificationCenter::currentNotificationCenter()
                .addNotificationRequest_withCompletionHandler(&request, None);
        }
    });
    center.requestAuthorizationWithOptions_completionHandler(UNAuthorizationOptions::Alert, &granted);
}

/// Non-activating borderless floating panel that does not take focus from the captured app.
fn floating_panel(mtm: MainThreadMarker, frame: NSRect) -> Retained<NSPanel> {
    let panel: Retained<NSPanel> = unsafe {
        msg_send![
            NSPanel::alloc(mtm),
            initWithContentRect: frame,
            styleMask: NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
            backing: NSBackingStoreType::Buffered,
            defer: false,
        ]
    };
    configure_floating(&panel);
    panel
}

/// Floats above regular windows on all desktops and over full-screen apps.
pub fn configure_floating(panel: &NSPanel) {
    // Otherwise orderOut and close would free the panel a second time, on top of Retained.
    unsafe { panel.setReleasedWhenClosed(false) };
    panel.setFloatingPanel(true);
    panel.setLevel(NSFloatingWindowLevel);
    panel.setHidesOnDeactivate(false);
    panel.setBecomesKeyOnlyIfNeeded(true);
    panel.setOpaque(false);
    panel.setHasShadow(true);
    panel.setBackgroundColor(Some(&NSColor::clearColor()));
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
}

/// Screen where the screenshot was taken, by the center of its area. If it is gone, the main one.
/// `None` only if no display is connected to the Mac.
pub fn screen_for(mtm: MainThreadMarker, shot: &Shot) -> Option<Retained<NSScreen>> {
    let center = geometry::center(to_cocoa(mtm, shot.global_rect));
    let screens = NSScreen::screens(mtm);
    screens
        .iter()
        .find(|s| geometry::contains(s.frame(), center))
        .or_else(|| screens.firstObject())
        .or_else(|| NSScreen::mainScreen(mtm))
}

/// Converts a rectangle from global CG coordinates to Cocoa window coordinates.
/// In CG the y axis goes down from the top of the main screen, in Cocoa up from its bottom.
pub fn to_cocoa(mtm: MainThreadMarker, global: NSRect) -> NSRect {
    let primary_height = NSScreen::screens(mtm).firstObject().map_or(0.0, |s| s.frame().size.height);
    NSRect::new(NSPoint::new(global.origin.x, primary_height - global.origin.y - global.size.height), global.size)
}

/// Bottom row preview buttons from left to right.
fn button_row() -> Vec<(&'static [u8], Sel, &'static str)> {
    let mut row = vec![
        (assets::SQUARE_PEN, sel!(editImage:), "Edit"),
        (assets::COPY, sel!(copyImage:), "Copy"),
        (assets::SAVE, sel!(saveImage:), "Save"),
        (assets::CLOUD_UPLOAD, sel!(uploadImage:), "Upload"),
        (assets::SCAN_TEXT, sel!(recognizeText:), "Recognize Text"),
        (assets::PIN, sel!(pinImage:), "Pin"),
    ];
    if !settings::upload_enabled() {
        row.retain(|(icon, ..)| *icon != assets::CLOUD_UPLOAD);
    }
    row
}

fn bar_width(buttons: usize) -> f64 {
    buttons as f64 * (BUTTON_SIZE + BUTTON_GAP) - BUTTON_GAP + 2.0 * BAR_PAD_X
}

fn bar_height() -> f64 {
    BUTTON_SIZE + 2.0 * BAR_PAD_Y
}

/// Preview size is the thumbnail, but not smaller than the glass pills need.
fn frame_size(image: NSSize, buttons: usize) -> NSSize {
    NSSize::new(
        image.width.max(bar_width(buttons) + 2.0 * INSET),
        image.height.max(CLOSE_SIZE + bar_height() + 3.0 * INSET),
    )
}

/// Fits the screenshot size into the limit, keeping proportions. Small screenshots are not stretched.
fn fit(size: NSSize, limit: NSSize) -> NSSize {
    let ratio = (limit.width / size.width).min(limit.height / size.height).min(1.0);
    NSSize::new((size.width * ratio).round().max(1.0), (size.height * ratio).round().max(1.0))
}

/// Holds the closed panel until the end of the current event and frees it on the next main queue step.
pub fn retire(panel: Retained<NSPanel>) {
    RETIRED.with_borrow_mut(|retired| retired.push(panel));
    DispatchQueue::main().exec_async(|| drop(RETIRED.take()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbnail_keeps_aspect_and_never_upscales() {
        // a wide screenshot hits the width
        assert_eq!(fit(NSSize::new(2580.0, 1080.0), MAX_SIZE), NSSize::new(240.0, 100.0));
        // a tall one hits the height
        assert_eq!(fit(NSSize::new(400.0, 1200.0), MAX_SIZE), NSSize::new(59.0, 176.0));
        // a small one stays as is
        assert_eq!(fit(NSSize::new(100.0, 60.0), MAX_SIZE), NSSize::new(100.0, 60.0));
    }

    #[test]
    fn frame_fits_buttons_around_small_thumbnail() {
        // a narrow and short screenshot widens for a glass pill of 6 buttons and the close pill
        assert_eq!(frame_size(NSSize::new(53.0, 40.0), 6), NSSize::new(216.0, 84.0));
        // a large one keeps the thumbnail size
        assert_eq!(frame_size(NSSize::new(240.0, 100.0), 6), NSSize::new(240.0, 100.0));
    }
}
