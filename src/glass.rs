//! Liquid Glass surfaces, adaptive accessibility helpers and motion primitives.
//!
//! Uses `NSGlassEffectView` on macOS 26+ (with interactive feedback on macOS 27+),
//! falls back to `NSVisualEffectView` on macOS 14–15, and switches to high-contrast
//! opaque surfaces when Reduce Transparency is enabled.

use std::ptr::NonNull;

use block2::RcBlock;
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{MainThreadMarker, MainThreadOnly, Message, msg_send, sel};
use objc2_app_kit::{
    NSAccessibility, NSAnimationContext, NSAutoresizingMaskOptions, NSBox, NSBoxType, NSButton, NSColor, NSFont,
    NSFontWeightMedium, NSFontWeightRegular, NSFontWeightSemibold, NSTintProminence, NSTitlePosition, NSToolbarItem,
    NSToolbarItemStyle, NSView, NSVisualEffectBlendingMode, NSVisualEffectMaterial, NSVisualEffectState,
    NSVisualEffectView, NSWorkspace,
};
use objc2_foundation::{NSObjectProtocol, NSPoint, NSRect, NSSize, NSString};

/// Whether the user asked macOS to reduce interface transparency.
pub fn reduced_transparency() -> bool {
    NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceTransparency()
}

/// Whether the user asked macOS to reduce interface motion.
pub fn reduced_motion() -> bool {
    NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
}

/// Wraps `content` in a Liquid Glass surface on macOS 26+, a vibrant visual effect view on
/// macOS 14–15, or an opaque high-contrast surface when Reduce Transparency is on.
pub fn surface(
    mtm: MainThreadMarker,
    frame: NSRect,
    radius: f64,
    interactive: bool,
    behind_window: bool,
    content: &NSView,
) -> Retained<NSView> {
    let bounds = NSRect::new(NSPoint::ZERO, frame.size);
    content.setTranslatesAutoresizingMaskIntoConstraints(true);
    content.setFrame(bounds);
    content.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );

    if reduced_transparency() {
        return opaque_box(mtm, frame, radius, content);
    }

    if let Some(glass) = native_glass(frame, radius, interactive, content) {
        return glass;
    }

    let effect = NSVisualEffectView::initWithFrame(NSVisualEffectView::alloc(mtm), frame);
    effect.setMaterial(if behind_window { NSVisualEffectMaterial::HUDWindow } else { NSVisualEffectMaterial::Popover });
    effect.setBlendingMode(if behind_window {
        NSVisualEffectBlendingMode::BehindWindow
    } else {
        NSVisualEffectBlendingMode::WithinWindow
    });
    effect.setState(NSVisualEffectState::Active);
    effect.setWantsLayer(true);
    set_layer_radius(&effect, radius);
    effect.addSubview(content);
    effect.into_super()
}

/// Native macOS 26+ `NSGlassEffectView`, resolved at runtime so macOS 14–15 never fail to link.
fn native_glass(frame: NSRect, radius: f64, interactive: bool, content: &NSView) -> Option<Retained<NSView>> {
    let cls = AnyClass::get(c"NSGlassEffectView")?;
    // SAFETY: `NSGlassEffectView` is an `NSView` subclass whose `initWithFrame:`,
    // `setCornerRadius:`, `setContentView:` and optional macOS 27+ `setEffectIsInteractive:`
    // selectors follow standard AppKit ownership semantics on the main thread.
    unsafe {
        let allocated: Allocated<NSView> = msg_send![cls, alloc];
        let view: Option<Retained<NSView>> = msg_send![allocated, initWithFrame: frame];
        let view = view?;
        let _: () = msg_send![&*view, setCornerRadius: radius];
        if interactive && view.respondsToSelector(sel!(setEffectIsInteractive:)) {
            let _: () = msg_send![&*view, setEffectIsInteractive: true];
        }
        let _: () = msg_send![&*view, setContentView: Some(content)];
        Some(view)
    }
}

/// Opaque fallback surface used when Reduce Transparency is enabled.
fn opaque_box(mtm: MainThreadMarker, frame: NSRect, radius: f64, content: &NSView) -> Retained<NSView> {
    let container = NSBox::initWithFrame(NSBox::alloc(mtm), frame);
    container.setBoxType(NSBoxType::Custom);
    container.setTitlePosition(NSTitlePosition::NoTitle);
    container.setCornerRadius(radius);
    container.setBorderWidth(1.0);
    container.setBorderColor(&NSColor::separatorColor());
    container.setFillColor(&NSColor::windowBackgroundColor());
    container.setContentViewMargins(NSSize::ZERO);
    container.setContentView(Some(content));
    container.into_super()
}

/// Updates the corner radius of a surface returned by [`surface`].
pub fn set_corner_radius(view: &NSView, radius: f64) {
    if view.respondsToSelector(sel!(setCornerRadius:)) {
        // SAFETY: `respondsToSelector:` confirmed `setCornerRadius:` (CGFloat) on `NSGlassEffectView` or `NSBox`.
        unsafe {
            let _: () = msg_send![view, setCornerRadius: radius];
        }
    } else {
        set_layer_radius(view, radius);
    }
}

fn set_layer_radius(view: &NSView, radius: f64) {
    // SAFETY: `CALayer`'s `setCornerRadius:` and `setMasksToBounds:` exist on every macOS version.
    unsafe {
        let layer: Option<Retained<AnyObject>> = msg_send![view, layer];
        if let Some(layer) = layer {
            let _: () = msg_send![&*layer, setCornerRadius: radius];
            let _: () = msg_send![&*layer, setMasksToBounds: true];
        }
    }
}

/// Applies Liquid Glass prominent styling to a primary toolbar action on macOS 26+.
pub fn set_prominent(item: &NSToolbarItem) {
    item.setBordered(true);
    if item.respondsToSelector(sel!(setStyle:)) {
        item.setStyle(NSToolbarItemStyle::Prominent);
    }
}

/// Gives a button primary accent prominence in a macOS 14+ safe way.
pub fn set_primary_button(button: &NSButton) {
    button.setBezelColor(Some(&NSColor::controlAccentColor()));
    if button.respondsToSelector(sel!(setTintProminence:)) {
        button.setTintProminence(NSTintProminence::Primary);
    }
}

/// Smoothly fades a view's alpha, or jumps immediately when Reduce Motion is enabled.
pub fn set_alpha(view: &NSView, alpha: f64, duration: f64) {
    if reduced_motion() || duration <= 0.0 {
        view.setAlphaValue(alpha);
        return;
    }
    let changes = RcBlock::new(move |context: NonNull<NSAnimationContext>| {
        // SAFETY: AppKit passes a valid `NSAnimationContext` for the duration of the block.
        unsafe { context.as_ref() }.setDuration(duration);
        // SAFETY: `animator` returns a proxy accepting `setAlphaValue:` on the main thread.
        let animator: Retained<NSView> = unsafe { msg_send![view, animator] };
        animator.setAlphaValue(alpha);
    });
    NSAnimationContext::runAnimationGroup(&changes);
}

/// Fades a floating glass control in or out while keeping it non-interactive when hidden.
/// Rapid hover toggles remain safe because the completion block checks the final alpha before hiding.
pub fn set_visible(view: &NSView, visible: bool, enter: f64, exit: f64) {
    if visible {
        view.setHidden(false);
        set_alpha(view, 1.0, enter);
        return;
    }
    if reduced_motion() || exit <= 0.0 {
        view.setAlphaValue(0.0);
        view.setHidden(true);
        return;
    }
    let retained = view.retain();
    let changes = RcBlock::new(move |context: NonNull<NSAnimationContext>| {
        // SAFETY: AppKit passes a valid `NSAnimationContext` for the duration of the block.
        unsafe { context.as_ref() }.setDuration(exit);
        // SAFETY: `animator` returns a proxy accepting `setAlphaValue:` on the main thread.
        let animator: Retained<NSView> = unsafe { msg_send![view, animator] };
        animator.setAlphaValue(0.0);
    });
    let completion = RcBlock::new(move || {
        if retained.alphaValue() < 0.01 {
            retained.setHidden(true);
        }
    });
    NSAnimationContext::runAnimationGroup_completionHandler(&changes, Some(&completion));
}

/// Subtle translucent grouped card for settings sections, matching macOS System Settings.
pub fn card(mtm: MainThreadMarker, content: &NSView, padding: f64) -> Retained<NSBox> {
    let container = NSBox::new(mtm);
    container.setBoxType(NSBoxType::Custom);
    container.setTitlePosition(NSTitlePosition::NoTitle);
    container.setCornerRadius(10.0);
    container.setBorderWidth(0.5);
    container.setBorderColor(&NSColor::separatorColor());
    let fill =
        if reduced_transparency() { NSColor::controlBackgroundColor() } else { NSColor::quaternarySystemFillColor() };
    container.setFillColor(&fill);
    container.setContentViewMargins(NSSize::ZERO);

    let holder = NSView::new(mtm);
    content.setTranslatesAutoresizingMaskIntoConstraints(false);
    holder.addSubview(content);
    content.leadingAnchor().constraintEqualToAnchor_constant(&holder.leadingAnchor(), padding).setActive(true);
    content.trailingAnchor().constraintEqualToAnchor_constant(&holder.trailingAnchor(), -padding).setActive(true);
    content.topAnchor().constraintEqualToAnchor_constant(&holder.topAnchor(), padding).setActive(true);
    content.bottomAnchor().constraintEqualToAnchor_constant(&holder.bottomAnchor(), -padding).setActive(true);
    container.setContentView(Some(&holder));
    container
}

/// Tabular-digit system font so live counters, dimensions and zoom levels never jitter horizontally.
pub fn tabular_font(size: f64) -> Retained<NSFont> {
    // SAFETY: `NSFontWeightRegular` is an immutable AppKit constant.
    NSFont::monospacedDigitSystemFontOfSize_weight(size, unsafe { NSFontWeightRegular })
}

/// Medium tabular-digit system font for compact interactive controls such as zoom pills.
pub fn medium_tabular_font(size: f64) -> Retained<NSFont> {
    // SAFETY: `NSFontWeightMedium` is an immutable AppKit constant.
    NSFont::monospacedDigitSystemFontOfSize_weight(size, unsafe { NSFontWeightMedium })
}

/// Semibold tabular-digit system font for badges and shortcut readouts.
pub fn semibold_tabular_font(size: f64) -> Retained<NSFont> {
    // SAFETY: `NSFontWeightSemibold` is an immutable AppKit constant.
    NSFont::monospacedDigitSystemFontOfSize_weight(size, unsafe { NSFontWeightSemibold })
}

/// Assigns both VoiceOver label and hover tooltip to an icon-only control.
pub fn describe(control: &NSView, accessible_name: &str, tooltip: &str) {
    control.setAccessibilityLabel(Some(&NSString::from_str(accessible_name)));
    control.setToolTip(Some(&NSString::from_str(tooltip)));
}
