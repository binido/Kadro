//! Editor: zoomable canvas, crop, resize, annotations, undo and screenshot output.
//!
//! Edits live in [`document::History`], and the canvas always shows an image redrawn
//! from the base and the document. The annotation being dragged is drawn on top by
//! the `Marks` layer so the whole screenshot is not redrawn on every move. The window lives in `EDITORS` until closed.

use std::cell::{Cell, OnceCell, RefCell};
use std::path::Path;
use std::ptr::NonNull;

use block2::RcBlock;
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAffineTransformNSAppKitAdditions, NSAlert, NSAlertFirstButtonReturn, NSApplication, NSAutoresizingMaskOptions,
    NSBackingStoreType, NSBeep, NSBezelStyle, NSBezierPath, NSBox, NSBoxType, NSButton, NSButtonType,
    NSCellImagePosition, NSClipView, NSColor, NSColorSpace, NSColorWell, NSColorWellStyle, NSCompositingOperation,
    NSControlStateValueOff, NSControlStateValueOn, NSControlTextEditingDelegate, NSCursor, NSEvent,
    NSEventModifierFlags, NSEventType, NSFloatingWindowLevel, NSGraphicsContext, NSGridCellPlacement, NSGridView,
    NSImage, NSImageScaling, NSImageView, NSMenu, NSMenuDelegate, NSMenuItem, NSMenuToolbarItem, NSModalResponseOK,
    NSNormalWindowLevel, NSOpenPanel, NSPasteboard, NSPasteboardTypePNG, NSPasteboardTypeString, NSPasteboardTypeTIFF,
    NSPopUpButton, NSPopover, NSPopoverBehavior, NSPrintOperation, NSRectFill, NSRectFillUsingOperation, NSResponder,
    NSSavePanel, NSScreen, NSScrollView, NSScrollViewDidEndLiveMagnifyNotification, NSSlider, NSStackView,
    NSStackViewGravity, NSTextAlignment, NSTextField, NSTextFieldDelegate, NSTitlePosition, NSToolbar,
    NSToolbarDelegate, NSToolbarDisplayMode, NSToolbarFlexibleSpaceItemIdentifier, NSToolbarItem,
    NSToolbarItemValidation, NSToolbarSpaceItemIdentifier, NSTrackingArea, NSTrackingAreaOptions,
    NSUserInterfaceLayoutOrientation, NSView, NSViewController, NSWindow, NSWindowDelegate, NSWindowStyleMask,
    NSWindowToolbarStyle,
};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::CGImage;
use objc2_foundation::{
    NSAffineTransform, NSArray, NSCopying, NSEdgeInsets, NSNotification, NSNotificationCenter, NSObject,
    NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, NSTimer, ns_string,
};
use objc2_uniform_type_identifiers::UTType;

use crate::annotation::{self, Annotation, Color, Grip, Point, Size, Snap, Tool};
use crate::backdrop::{self, Backdrop, Fill, Layout};
use crate::capture::Shot;
use crate::document::{self, Doc, History, PixelRect, State, present};
use crate::paint::{self, Mode};
use crate::settings::{DefaultZoom, EscAction, Settings};
use crate::{assets, glass, keys, measure, output, overlay, pin, preview, recognize, upload};

const ZOOM_STEP: f64 = 1.25;
const MIN_ZOOM: f64 = 0.05;
const MAX_ZOOM: f64 = 32.0;
/// On open the window takes at most this share of the screen.
const MAX_SCREEN_SHARE: f64 = 0.85;
const MIN_WINDOW: NSSize = NSSize::new(720.0, 560.0);
const DOCK_BUTTON: f64 = 28.0;
const DOCK_PAD: f64 = 6.0;
const DOCK_WIDTH: f64 = DOCK_BUTTON + 2.0 * DOCK_PAD;
const DOCK_INSET: f64 = 12.0;
const DOCK_CLEARANCE: f64 = DOCK_WIDTH + 2.0 * DOCK_INSET;
/// How many screen points the mouse can miss an annotation by.
const HIT_TOLERANCE: f64 = 6.0;

unsafe extern "C" {
    fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
}

thread_local! {
    static EDITORS: RefCell<Vec<Retained<Editor>>> = const { RefCell::new(Vec::new()) };
    // Closed editors live until the end of the close handler, they must not be freed in the middle of it.
    static RETIRED: RefCell<Vec<Retained<Editor>>> = const { RefCell::new(Vec::new()) };
    /// Editor waiting for an area screenshot to paste.
    static ADD_TARGET: RefCell<Option<Weak<Editor>>> = const { RefCell::new(None) };
}

/// Toolbar button: identifier, label, tooltip, icon, action and whether it is the primary CTA.
struct Button {
    id: &'static str,
    label: &'static str,
    tooltip: &'static str,
    icon: &'static [u8],
    action: Sel,
    prominent: bool,
}

fn buttons() -> [Button; 9] {
    [
        Button {
            id: "undo",
            label: "Undo",
            tooltip: "Undo (⌘Z)",
            icon: assets::UNDO,
            action: sel!(undoEdit:),
            prominent: false,
        },
        Button {
            id: "redo",
            label: "Redo",
            tooltip: "Redo (⇧⌘Z)",
            icon: assets::REDO,
            action: sel!(redoEdit:),
            prominent: false,
        },
        Button {
            id: "crop",
            label: "Crop",
            tooltip: "Crop (C)",
            icon: assets::CROP,
            action: sel!(toggleCrop:),
            prominent: false,
        },
        Button {
            id: "resize",
            label: "Resize",
            tooltip: "Resize",
            icon: assets::SCALING,
            action: sel!(resize:),
            prominent: false,
        },
        Button {
            id: "backdrop",
            label: "Backdrop",
            tooltip: "Backdrop",
            icon: assets::WALLPAPER,
            action: sel!(showBackdrop:),
            prominent: false,
        },
        Button {
            id: "addCapture",
            label: "Add Capture",
            tooltip: "Add Capture",
            icon: assets::IMAGE_PLUS,
            action: sel!(addCapture:),
            prominent: false,
        },
        Button {
            id: "recognize",
            label: "Recognize Text",
            tooltip: "Recognize Text",
            icon: assets::SCAN_TEXT,
            action: sel!(recognizeText:),
            prominent: false,
        },
        Button {
            id: "save",
            label: "Save",
            tooltip: "Save (⌘S)",
            icon: assets::SAVE,
            action: sel!(saveImage:),
            prominent: false,
        },
        Button {
            id: "copy",
            label: "Copy",
            tooltip: "Copy (⌘C)",
            icon: assets::COPY,
            action: sel!(copyImage:),
            prominent: true,
        },
    ]
}

/// Default toolbar layout: "" is a group space, "flex" pushes export actions to the right.
/// "style" is inserted next to "size" only when the active tool or selection has styles.
const TOOLBAR_LAYOUT: [&str; 16] = [
    "undo",
    "redo",
    "",
    "crop",
    "resize",
    "backdrop",
    "",
    "color",
    "size",
    "",
    "addCapture",
    "recognize",
    "flex",
    "more",
    "save",
    "copy",
];

/// What the mouse does on the canvas.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pointer {
    Select,
    Draw(Tool),
    /// Color picker: shows the color under the mouse and copies it on click.
    Pick,
}

/// Tools on the left panel: what the mouse does, tooltip, icon and key.
const PALETTE: [(Pointer, &str, &[u8], u16); 15] = [
    (Pointer::Select, "Select (V)", assets::POINTER, keys::V),
    (Pointer::Draw(Tool::Arrow), "Arrow (A)", assets::ARROW, keys::A),
    (Pointer::Draw(Tool::Line), "Line (L)", assets::LINE, keys::L),
    (Pointer::Draw(Tool::Rect), "Rectangle (R)", assets::RECT, keys::R),
    (Pointer::Draw(Tool::Oval), "Oval (O)", assets::OVAL, keys::O),
    (Pointer::Draw(Tool::Pen), "Pen (P)", assets::PEN, keys::P),
    (Pointer::Draw(Tool::Highlighter), "Highlighter (H)", assets::HIGHLIGHTER, keys::H),
    (Pointer::Draw(Tool::Text), "Text (T)", assets::TEXT, keys::T),
    (Pointer::Draw(Tool::Counter), "Counter (N)", assets::COUNTER, keys::N),
    (Pointer::Draw(Tool::Blur), "Blur (B)", assets::BLUR, keys::B),
    (Pointer::Draw(Tool::Pixelate), "Pixelate (X)", assets::PIXELATE, keys::X),
    (Pointer::Draw(Tool::Spotlight), "Spotlight (S)", assets::SPOTLIGHT, keys::S),
    (Pointer::Draw(Tool::Magnifier), "Magnifier (M)", assets::MAGNIFIER, keys::M),
    (Pointer::Draw(Tool::Ruler), "Ruler (U), click to measure between edges", assets::RULER, keys::U),
    (Pointer::Pick, "Color Picker (I)", assets::PIPETTE, keys::I),
];

/// What the mouse is doing right now.
enum Drag {
    /// New annotation, not in the document yet.
    Draw(Annotation),
    /// Moving annotation `index`. `current` is how it looks now, `moved` tells whether it moved at all,
    /// `snap` is what it snapped to.
    Move {
        index: usize,
        grip: Grip,
        from: Point,
        original: Box<Annotation>,
        current: Annotation,
        moved: bool,
        snap: Snap,
    },
}

/// Backdrop popover controls.
struct BackdropControls {
    enabled: Retained<NSButton>,
    kind: Retained<NSPopUpButton>,
    color: Retained<NSColorWell>,
    randomize: Retained<NSButton>,
    reverse: Retained<NSButton>,
    padding: Retained<NSSlider>,
    padding_value: Retained<NSTextField>,
    shadow: Retained<NSSlider>,
    shadow_value: Retained<NSTextField>,
    radius: Retained<NSSlider>,
    radius_value: Retained<NSTextField>,
    outer_radius: Retained<NSSlider>,
    outer_radius_value: Retained<NSTextField>,
    inset: Retained<NSSlider>,
    inset_value: Retained<NSTextField>,
    aspect: Retained<NSPopUpButton>,
    auto_crop: Retained<NSButton>,
}

/// Floating Liquid Glass crop action bar.
struct CropHud {
    surface: Retained<NSView>,
    info: Retained<NSTextField>,
    apply: Retained<NSButton>,
}

struct EditorIvars {
    /// Document bases and added screenshots. 0 is the original, bases appear when annotations are flattened.
    images: RefCell<Vec<CFRetained<CGImage>>>,
    /// Screenshot pixels per point of the screen it was captured on. Used for export DPI and line widths.
    scale: f64,
    shot: Option<Shot>,
    history: RefCell<History<Doc>>,
    rendered: RefCell<CFRetained<CGImage>>,
    pointer: Cell<Pointer>,
    color: Cell<Color>,
    size: Cell<Size>,
    /// Selected style of each tool, by `Tool::index`.
    styles: Cell<[usize; Tool::ALL.len()]>,
    /// Color picker format, by index in `measure::FORMATS`.
    pick_format: Cell<usize>,
    /// Color under the picker and where it is, in base pixels.
    hover: Cell<Option<(Point, [u8; 3])>>,
    /// Where the screenshot sits on the backdrop canvas. Without a backdrop it fills the canvas.
    layout: Cell<Layout>,
    /// Last backdrop settings, so turning it back on restores them.
    last_backdrop: Cell<Backdrop>,
    backdrop_popover: OnceCell<Retained<NSPopover>>,
    backdrop_controls: OnceCell<BackdropControls>,
    selected: Cell<Option<usize>>,
    drag: RefCell<Option<Drag>>,
    /// Annotation missing from the canvas image while it is dragged.
    hidden: Cell<Option<usize>>,
    window: OnceCell<Retained<NSWindow>>,
    scroll: OnceCell<Retained<NSScrollView>>,
    canvas: OnceCell<Retained<Canvas>>,
    image_view: OnceCell<Retained<NSImageView>>,
    marks: OnceCell<Retained<Marks>>,
    dock: OnceCell<Retained<NSView>>,
    palette: OnceCell<Vec<Retained<ToolButton>>>,
    zoom_pill: OnceCell<Retained<NSView>>,
    zoom_label: OnceCell<Retained<NSButton>>,
    crop_hud: OnceCell<CropHud>,
    color_well: OnceCell<Retained<NSColorWell>>,
    size_popup: OnceCell<Retained<NSPopUpButton>>,
    style_popup: OnceCell<Retained<NSPopUpButton>>,
    /// Width and height fields of the open resize dialog.
    size_fields: RefCell<Option<(Retained<NSTextField>, Retained<NSTextField>)>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = EditorIvars]
    struct Editor;

    impl Editor {
        #[unsafe(method(undoEdit:))]
        fn undo_edit(&self, _sender: Option<&AnyObject>) {
            self.undo();
        }

        #[unsafe(method(redoEdit:))]
        fn redo_edit(&self, _sender: Option<&AnyObject>) {
            self.redo();
        }

        #[unsafe(method(toggleCrop:))]
        fn toggle_crop(&self, _sender: Option<&AnyObject>) {
            self.canvas().set_cropping(!self.canvas().ivars().cropping.get());
        }

        #[unsafe(method(applyCrop:))]
        fn apply_crop(&self, _sender: Option<&AnyObject>) {
            self.canvas().commit_crop();
        }

        #[unsafe(method(cancelCrop:))]
        fn cancel_crop(&self, _sender: Option<&AnyObject>) {
            self.canvas().set_cropping(false);
        }

        #[unsafe(method(zoomActual:))]
        fn zoom_actual_action(&self, _sender: Option<&AnyObject>) {
            self.zoom_actual();
        }

        #[unsafe(method(magnificationEnded:))]
        fn magnification_ended(&self, _notification: &NSNotification) {
            self.sync_zoom();
        }

        #[unsafe(method(uncrop:))]
        fn uncrop_action(&self, _sender: Option<&AnyObject>) {
            self.uncrop();
        }

        #[unsafe(method(resize:))]
        fn resize_action(&self, _sender: Option<&AnyObject>) {
            self.ask_size();
        }

        #[unsafe(method(rasterize:))]
        fn rasterize_action(&self, _sender: Option<&AnyObject>) {
            self.rasterize();
        }

        #[unsafe(method(zoomIn:))]
        fn zoom_in(&self, _sender: Option<&AnyObject>) {
            self.zoom_by(ZOOM_STEP);
        }

        #[unsafe(method(zoomOut:))]
        fn zoom_out(&self, _sender: Option<&AnyObject>) {
            self.zoom_by(1.0 / ZOOM_STEP);
        }

        #[unsafe(method(zoomToFit:))]
        fn zoom_to_fit(&self, _sender: Option<&AnyObject>) {
            self.fit();
        }

        #[unsafe(method(copyImage:))]
        fn copy_action(&self, _sender: Option<&AnyObject>) {
            self.copy();
        }

        #[unsafe(method(saveImage:))]
        fn save_action(&self, _sender: Option<&AnyObject>) {
            self.save();
        }

        #[unsafe(method(saveImageAs:))]
        fn save_as_action(&self, _sender: Option<&AnyObject>) {
            self.save_as();
        }

        #[unsafe(method(printImage:))]
        fn print_action(&self, _sender: Option<&AnyObject>) {
            self.print();
        }

        #[unsafe(method(addCapture:))]
        fn add_capture_action(&self, _sender: Option<&AnyObject>) {
            self.add_capture();
        }

        #[unsafe(method(showBackdrop:))]
        fn show_backdrop_action(&self, sender: &NSToolbarItem) {
            self.show_backdrop(sender);
        }

        #[unsafe(method(backdropChanged:))]
        fn backdrop_changed_action(&self, sender: &AnyObject) {
            self.backdrop_changed(sender);
        }

        #[unsafe(method(randomizeBackdrop:))]
        fn randomize_backdrop(&self, _sender: Option<&AnyObject>) {
            self.change_fill(|fill| fill.randomized(backdrop::seed()));
        }

        #[unsafe(method(reverseBackdrop:))]
        fn reverse_backdrop(&self, _sender: Option<&AnyObject>) {
            self.change_fill(Fill::reversed);
        }

        #[unsafe(method(uploadImage:))]
        fn upload_image(&self, _sender: Option<&AnyObject>) {
            upload::upload(self.mtm(), self.rendered(), self.ivars().scale, self.ivars().shot.clone());
        }

        #[unsafe(method(recognizeText:))]
        fn recognize_text(&self, _sender: Option<&AnyObject>) {
            recognize::recognize_and_show(self.rendered());
        }

        #[unsafe(method(exportGif:))]
        fn export_gif_action(&self, _sender: Option<&AnyObject>) {
            self.export_gif();
        }

        #[unsafe(method(chooseTool:))]
        fn choose_tool_action(&self, sender: &NSButton) {
            if let Some((pointer, ..)) = PALETTE.get(sender.tag() as usize) {
                self.choose(*pointer);
            }
        }

        #[unsafe(method(colorChanged:))]
        fn color_changed(&self, sender: &NSColorWell) {
            if let Some(color) = color_of(&sender.color()) {
                self.ivars().color.set(color);
                self.restyle(|a| a.color = color);
            }
        }

        #[unsafe(method(sizeChanged:))]
        fn size_changed(&self, sender: &NSPopUpButton) {
            if let Some(size) = Size::ALL.get(sender.indexOfSelectedItem() as usize) {
                self.ivars().size.set(*size);
                self.restyle(|a| a.size = *size);
            }
        }

        #[unsafe(method(styleChanged:))]
        fn style_changed(&self, sender: &NSPopUpButton) {
            let style = sender.indexOfSelectedItem().max(0) as usize;
            if self.ivars().pointer.get() == Pointer::Pick && self.ivars().selected.get().is_none() {
                return self.ivars().pick_format.set(style);
            }
            let Some(tool) = self.styled_tool() else { return };
            let mut styles = self.ivars().styles.get();
            styles[tool.index()] = style;
            self.ivars().styles.set(styles);
            self.restyle(|a| a.style = style);
        }
    }

    unsafe impl NSObjectProtocol for Editor {}

    unsafe impl NSWindowDelegate for Editor {
        #[unsafe(method(windowDidResize:))]
        fn window_did_resize(&self, _notification: &NSNotification) {
            self.layout_chrome();
        }

        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            // SAFETY: removing `self` from the default notification center before teardown is always valid.
            unsafe { NSNotificationCenter::defaultCenter().removeObserver(self) };
            let closed = EDITORS.with_borrow_mut(|editors| {
                let index = editors.iter().position(|e| std::ptr::from_ref::<Editor>(e) == std::ptr::from_ref(self))?;
                Some(editors.remove(index))
            });
            if let Some(editor) = closed {
                RETIRED.with_borrow_mut(|retired| retired.push(editor));
                dispatch2::DispatchQueue::main().exec_async(|| drop(RETIRED.take()));
                // malloc keeps freed screenshot buffers in reserve, and Kadro would stay at hundreds
                // of megabytes after the editor closes. A second later Core Animation has released
                // its copies of the image, and the free memory goes back to the system.
                let relieve = RcBlock::new(|_timer: NonNull<NSTimer>| {
                    // SAFETY: null means all malloc zones, the function returns only free memory to the system.
                    unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) };
                });
                unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(1.0, false, &relieve) };
            }
        }
    }

    unsafe impl NSToolbarDelegate for Editor {
        #[unsafe(method_id(toolbar:itemForItemIdentifier:willBeInsertedIntoToolbar:))]
        fn toolbar_item(&self, _toolbar: &NSToolbar, identifier: &NSString, _inserted: bool) -> Option<Retained<NSToolbarItem>> {
            self.toolbar_item_for(identifier)
        }

        #[unsafe(method_id(toolbarDefaultItemIdentifiers:))]
        fn default_items(&self, _toolbar: &NSToolbar) -> Retained<NSArray<NSString>> {
            toolbar_identifiers(false)
        }

        #[unsafe(method_id(toolbarAllowedItemIdentifiers:))]
        fn allowed_items(&self, _toolbar: &NSToolbar) -> Retained<NSArray<NSString>> {
            toolbar_identifiers(true)
        }
    }

    unsafe impl NSToolbarItemValidation for Editor {
        #[unsafe(method(validateToolbarItem:))]
        fn validate_toolbar_item(&self, item: &NSToolbarItem) -> bool {
            match item.itemIdentifier().to_string().as_str() {
                "undo" => self.ivars().history.borrow().can_undo(),
                "redo" => self.ivars().history.borrow().can_redo(),
                _ => true,
            }
        }
    }

    unsafe impl NSMenuDelegate for Editor {
        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_needs_update(&self, menu: &NSMenu) {
            let (width, height) = self.original_size();
            let doc = self.doc();
            let cropped = doc.state.is_cropped(width, height);
            let has_annotations = !doc.annotations.is_empty();
            for item in menu.itemArray() {
                let enabled = match item.tag() {
                    1 => cropped,
                    2 | 3 => has_annotations,
                    _ => true,
                };
                item.setEnabled(enabled);
            }
        }
    }

    unsafe impl NSControlTextEditingDelegate for Editor {
        // Width and height are linked by aspect ratio, editing one field recalculates the other.
        #[unsafe(method(controlTextDidChange:))]
        fn size_field_changed(&self, notification: &NSNotification) {
            let fields = self.ivars().size_fields.borrow();
            let Some((width_field, height_field)) = fields.as_ref() else { return };
            let state = self.state();
            let ratio = state.height / state.width;
            let edited = notification.object();
            let width_ptr = std::ptr::from_ref::<NSTextField>(width_field).cast::<AnyObject>();
            let is_width = edited.as_deref().is_some_and(|o| std::ptr::from_ref(o) == width_ptr);
            if is_width {
                if let Some(width) = parse(width_field) {
                    height_field.setStringValue(&NSString::from_str(&format!("{}", (width * ratio).round())));
                }
            } else if let Some(height) = parse(height_field) {
                width_field.setStringValue(&NSString::from_str(&format!("{}", (height / ratio).round())));
            }
        }
    }

    unsafe impl NSTextFieldDelegate for Editor {}
);

fn toolbar_identifiers(include_style: bool) -> Retained<NSArray<NSString>> {
    // SAFETY: system constants are immutable strings that live for the whole process.
    let (space, flexible) = unsafe { (NSToolbarSpaceItemIdentifier, NSToolbarFlexibleSpaceItemIdentifier) };
    let mut ids = Vec::new();
    for id in TOOLBAR_LAYOUT {
        match id {
            "" => ids.push(space.copy()),
            "flex" => ids.push(flexible.copy()),
            _ => ids.push(NSString::from_str(id)),
        }
        if include_style && id == "size" {
            ids.push(NSString::from_str("style"));
        }
    }
    NSArray::from_retained_slice(&ids)
}

fn parse(field: &NSTextField) -> Option<f64> {
    field.stringValue().to_string().trim().parse::<f64>().ok().filter(|v| *v >= 1.0)
}

fn color_of(color: &NSColor) -> Option<Color> {
    let srgb = color.colorUsingColorSpace(&NSColorSpace::sRGBColorSpace())?;
    Some(Color {
        red: srgb.redComponent(),
        green: srgb.greenComponent(),
        blue: srgb.blueComponent(),
        alpha: srgb.alphaComponent(),
    })
}

impl Editor {
    fn toolbar_item_for(&self, identifier: &NSString) -> Option<Retained<NSToolbarItem>> {
        let id = identifier.to_string();
        if id == "more" {
            let item = NSMenuToolbarItem::initWithItemIdentifier(NSMenuToolbarItem::alloc(self.mtm()), identifier);
            item.setLabel(ns_string!("More"));
            item.setToolTip(Some(ns_string!("More Actions")));
            item.setImage(assets::icon(assets::ELLIPSIS, 17.0).as_deref());
            item.setShowsIndicator(false);
            item.setMenu(&self.more_menu());
            return Some(item.into_super());
        }
        let item = NSToolbarItem::initWithItemIdentifier(NSToolbarItem::alloc(self.mtm()), identifier);
        let ivars = self.ivars();
        let control: Option<(&str, Retained<NSView>)> = match id.as_str() {
            "color" => ivars.color_well.get().map(|c| ("Color", view(c))),
            "size" => ivars.size_popup.get().map(|c| ("Size", view(c))),
            "style" => ivars.style_popup.get().map(|c| ("Style", view(c))),
            _ => None,
        };
        if let Some((label, control)) = control {
            item.setLabel(&NSString::from_str(label));
            item.setToolTip(Some(&NSString::from_str(label)));
            // The toolbar packs items tight by their visible frame, only the wrapper has margins.
            let padded = NSStackView::stackViewWithViews(&NSArray::from_retained_slice(&[control]), self.mtm());
            padded.setEdgeInsets(NSEdgeInsets { top: 0.0, left: 4.0, bottom: 0.0, right: 4.0 });
            item.setView(Some(&padded));
            return Some(item);
        }
        let button = buttons().into_iter().find(|b| id == b.id)?;
        item.setLabel(&NSString::from_str(button.label));
        item.setToolTip(Some(&NSString::from_str(button.tooltip)));
        item.setImage(assets::icon(button.icon, 17.0).as_deref());
        if button.prominent {
            glass::set_prominent(&item);
        }
        unsafe {
            item.setTarget(Some(self));
            item.setAction(Some(button.action));
        }
        Some(item)
    }

    fn more_menu(&self) -> Retained<NSMenu> {
        let mtm = self.mtm();
        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);
        menu.setDelegate(Some(ProtocolObject::from_ref(self)));
        let add = |title: &str, action: Sel, icon: &[u8], tag: isize, key: &str, mods: NSEventModifierFlags| {
            let item = unsafe {
                menu.addItemWithTitle_action_keyEquivalent(
                    &NSString::from_str(title),
                    Some(action),
                    &NSString::from_str(key),
                )
            };
            unsafe { item.setTarget(Some(self)) };
            item.setImage(assets::icon(icon, 15.0).as_deref());
            item.setTag(tag);
            if !key.is_empty() {
                item.setKeyEquivalentModifierMask(mods);
            }
        };
        add("Uncrop", sel!(uncrop:), assets::EXPAND, 1, "", NSEventModifierFlags::empty());
        add("Rasterize Annotations", sel!(rasterize:), assets::LAYERS, 2, "", NSEventModifierFlags::empty());
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        add(
            "Save As…",
            sel!(saveImageAs:),
            assets::FOLDER_OPEN,
            0,
            "s",
            NSEventModifierFlags::Command | NSEventModifierFlags::Shift,
        );
        if crate::settings::upload_enabled() {
            add("Upload", sel!(uploadImage:), assets::CLOUD_UPLOAD, 0, "", NSEventModifierFlags::empty());
        }
        add("Export GIF…", sel!(exportGif:), assets::FILM, 3, "", NSEventModifierFlags::empty());
        add("Print…", sel!(printImage:), assets::PRINTER, 0, "p", NSEventModifierFlags::Command);
        menu
    }

    fn canvas(&self) -> &Canvas {
        self.ivars().canvas.get().expect("built with the window")
    }

    fn window(&self) -> &NSWindow {
        self.ivars().window.get().expect("built with the window")
    }

    fn scroll(&self) -> &NSScrollView {
        self.ivars().scroll.get().expect("built with the window")
    }

    fn doc(&self) -> Doc {
        self.ivars().history.borrow().current().clone()
    }

    fn state(&self) -> State {
        self.ivars().history.borrow().current().state
    }

    fn base(&self, doc: &Doc) -> CFRetained<CGImage> {
        self.ivars().images.borrow()[doc.base].clone()
    }

    fn original_size(&self) -> (f64, f64) {
        let image = &self.ivars().images.borrow()[0];
        (CGImage::width(Some(image)) as f64, CGImage::height(Some(image)) as f64)
    }

    /// Applies a new document: records it in the history and redraws the canvas.
    /// The canvas is resized if the crop, size or backdrop changed.
    fn apply(&self, doc: Doc) {
        let refit = doc.state != self.state();
        self.ivars().history.borrow_mut().push(doc);
        self.refresh(refit);
    }

    fn undo(&self) {
        let before = self.state();
        let moved = self.ivars().history.borrow_mut().undo();
        if moved { self.after_history(before) } else { NSBeep() }
    }

    fn redo(&self) {
        let before = self.state();
        let moved = self.ivars().history.borrow_mut().redo();
        if moved { self.after_history(before) } else { NSBeep() }
    }

    /// After undo or redo the selection may point to another or a missing annotation.
    fn after_history(&self, before: State) {
        self.ivars().drag.take();
        self.ivars().hidden.set(None);
        self.ivars().selected.set(None);
        self.sync_controls();
        self.sync_backdrop_controls();
        self.refresh(self.state() != before);
    }

    fn uncrop(&self) {
        let (width, height) = self.original_size();
        let doc = self.doc();
        if doc.state.is_cropped(width, height) {
            self.apply(Doc { state: doc.state.uncropped(width, height), ..doc });
        } else {
            NSBeep();
        }
    }

    /// Crops to the canvas selection converted to output pixels.
    fn crop_to(&self, selection: NSRect) {
        let doc = self.doc();
        let size = self.canvas().frame().size;
        let layout = self.ivars().layout.get();
        let factor = layout.width / size.width;
        let rect = PixelRect::new(
            selection.origin.x * factor - layout.content.0,
            // The canvas has the origin at the bottom, screenshot pixels at the top.
            (size.height - selection.origin.y - selection.size.height) * factor - layout.content.1,
            selection.size.width * factor,
            selection.size.height * factor,
        );
        self.apply(Doc { state: doc.state.cropped(rect), ..doc });
    }

    /// Flattens annotations into a new base. Undo restores both the annotations and the previous base.
    fn rasterize(&self) {
        let doc = self.doc();
        if doc.annotations.is_empty() {
            return NSBeep();
        }
        let Some(image) = document::rasterize(&self.ivars().images.borrow(), &doc, self.ivars().scale) else {
            return eprintln!("kadro: failed to rasterize annotations");
        };
        let base = self.keep(image);
        self.ivars().selected.set(None);
        self.sync_controls();
        self.apply(Doc { annotations: Vec::new(), base, ..doc });
    }

    /// Stores the image in the editor image list and returns its index.
    fn keep(&self, image: CFRetained<CGImage>) -> usize {
        let mut images = self.ivars().images.borrow_mut();
        images.push(image);
        images.len() - 1
    }

    /// Redraws the output and fits the canvas to it.
    fn refresh(&self, refit: bool) {
        let doc = self.doc();
        let presented = present(&self.ivars().images.borrow(), &doc, self.ivars().hidden.get(), self.ivars().scale);
        let Some((image, layout)) = presented else {
            return eprintln!("kadro: failed to render the edited image");
        };
        let before = self.ivars().layout.replace(layout);
        let resized = (before.width, before.height) != (layout.width, layout.height);
        let size = self.points(layout.width, layout.height);
        let ns_image = NSImage::initWithCGImage_size(NSImage::alloc(), &image, size);
        *self.ivars().rendered.borrow_mut() = image;
        let image_view = self.ivars().image_view.get().expect("built with the window");
        image_view.setImage(Some(&ns_image));
        self.canvas().setFrameSize(size);
        self.window().setSubtitle(&NSString::from_str(&format!("{} × {}", layout.width, layout.height)));
        self.redraw_marks();
        if let Some(toolbar) = self.window().toolbar() {
            toolbar.validateVisibleItems();
        }
        if refit || resized {
            self.fit();
        }
    }

    fn redraw_marks(&self) {
        if let Some(marks) = self.ivars().marks.get() {
            marks.setNeedsDisplay(true);
        }
    }

    /// Positions the floating Liquid Glass dock, zoom pill, crop HUD and scroll insets.
    fn layout_chrome(&self) {
        let Some(window) = self.ivars().window.get() else { return };
        let Some(root) = window.contentView() else { return };
        let bounds = root.bounds();
        let safe = window.contentLayoutRect();
        let top_inset = (bounds.size.height - safe.size.height).max(0.0);

        if let Some(scroll) = self.ivars().scroll.get() {
            scroll.setContentInsets(NSEdgeInsets {
                top: top_inset + 12.0,
                left: DOCK_CLEARANCE,
                bottom: 50.0,
                right: 16.0,
            });
        }
        if let Some(dock) = self.ivars().dock.get() {
            let size = dock.frame().size;
            let y = safe.origin.y + ((safe.size.height - size.height) / 2.0).max(8.0);
            dock.setFrameOrigin(NSPoint::new(DOCK_INSET, y));
        }
        if let Some(zoom) = self.ivars().zoom_pill.get() {
            let size = zoom.frame().size;
            zoom.setFrameOrigin(NSPoint::new(bounds.size.width - size.width - 14.0, 14.0));
        }
        if let Some(hud) = self.ivars().crop_hud.get() {
            let size = hud.surface.frame().size;
            let right_limit =
                self.ivars().zoom_pill.get().map_or(bounds.size.width - 14.0, |z| z.frame().origin.x - 10.0);
            let ideal_x = DOCK_CLEARANCE + (bounds.size.width - DOCK_CLEARANCE - size.width) / 2.0;
            let x = ideal_x.min(right_limit - size.width).max(DOCK_CLEARANCE);
            hud.surface.setFrameOrigin(NSPoint::new(x, 14.0));
        }
    }

    /// Size in points at which zoom 1 is one screenshot pixel per screen pixel.
    fn points(&self, width: f64, height: f64) -> NSSize {
        let backing = self.ivars().window.get().map_or(2.0, |w| w.backingScaleFactor());
        NSSize::new(width / backing, height / backing)
    }

    fn fit(&self) {
        self.scroll().magnifyToFitRect(self.canvas().bounds());
        self.sync_zoom();
    }

    fn zoom_by(&self, factor: f64) {
        let scroll = self.scroll();
        let visible = scroll.documentVisibleRect();
        let center =
            NSPoint::new(visible.origin.x + visible.size.width / 2.0, visible.origin.y + visible.size.height / 2.0);
        self.zoom_to(scroll.magnification() * factor, center);
    }

    fn zoom_to(&self, magnification: f64, center: NSPoint) {
        self.scroll().setMagnification_centeredAtPoint(magnification.clamp(MIN_ZOOM, MAX_ZOOM), center);
        self.sync_zoom();
    }

    fn zoom_actual(&self) {
        self.zoom_to(
            1.0,
            NSPoint::new(self.canvas().frame().size.width / 2.0, self.canvas().frame().size.height / 2.0),
        );
    }

    fn sync_zoom(&self) {
        if let Some(label) = self.ivars().zoom_label.get() {
            let percent = (self.scroll().magnification() * 100.0).round().max(1.0);
            label.setTitle(&NSString::from_str(&format!("{percent:.0}%")));
        }
    }

    /// Updates the floating Crop HUD visibility, live selection dimensions and Apply button state.
    fn sync_crop_hud(&self, cropping: bool, selection: Option<NSRect>) {
        let Some(hud) = self.ivars().crop_hud.get() else { return };
        if cropping {
            if let Some(sel) = selection.filter(|s| s.size.width >= 2.0 && s.size.height >= 2.0) {
                let size = self.canvas().frame().size;
                let layout = self.ivars().layout.get();
                let factor = layout.width / size.width.max(1.0);
                let w = (sel.size.width * factor).round().max(1.0);
                let h = (sel.size.height * factor).round().max(1.0);
                hud.info.setStringValue(&NSString::from_str(&format!("{w:.0} × {h:.0} px")));
                hud.apply.setEnabled(true);
            } else {
                hud.info.setStringValue(ns_string!("Drag to crop"));
                hud.apply.setEnabled(false);
            }
            glass::set_visible(&hud.surface, true, 0.14, 0.10);
        } else {
            glass::set_visible(&hud.surface, false, 0.14, 0.10);
        }
    }

    /// 100% if the screenshot fits the window, otherwise fit to window.
    fn initial_zoom(&self) {
        let fits = {
            let scroll = self.scroll();
            let insets = scroll.contentInsets();
            let content = scroll.contentSize();
            let avail_w = (content.width - insets.left - insets.right).max(1.0);
            let avail_h = (content.height - insets.top - insets.bottom).max(1.0);
            let size = self.canvas().frame().size;
            size.width <= avail_w && size.height <= avail_h
        };
        match Settings::load().default_zoom {
            DefaultZoom::Actual if fits => self.zoom_actual(),
            _ => self.fit(),
        }
    }

    /// Canvas point in base pixels.
    fn to_base(&self, p: NSPoint) -> Point {
        let state = self.state();
        let size = self.canvas().frame().size;
        let layout = self.ivars().layout.get();
        let x = p.x * layout.width / size.width - layout.content.0;
        let y = (size.height - p.y) * layout.height / size.height - layout.content.1;
        state.to_source(x, y)
    }

    /// Base pixels per screen point at the current zoom.
    fn base_per_point(&self) -> f64 {
        let state = self.state();
        let layout = self.ivars().layout.get();
        let points_per_output = self.canvas().frame().size.width / layout.width;
        state.crop.width / (state.width * points_per_output * self.scroll().magnification())
    }

    fn choose(&self, pointer: Pointer) {
        self.canvas().set_cropping(false);
        self.ivars().pointer.set(pointer);
        if let Some(palette) = self.ivars().palette.get() {
            for (button, (entry, ..)) in palette.iter().zip(PALETTE) {
                button.set_active(entry == pointer);
            }
        }
        if pointer != Pointer::Pick {
            self.ivars().hover.set(None);
            NSCursor::arrowCursor().set();
        }
        self.select(None);
    }

    fn select(&self, index: Option<usize>) {
        self.ivars().selected.set(index);
        self.sync_controls();
        self.redraw_marks();
    }

    /// Tool whose style the controls show and change: the selected annotation's or the current one.
    fn styled_tool(&self) -> Option<Tool> {
        match self.ivars().selected.get() {
            Some(index) => self.ivars().history.borrow().current().annotations.get(index).map(|a| a.tool),
            None => match self.ivars().pointer.get() {
                Pointer::Draw(tool) => Some(tool),
                Pointer::Select | Pointer::Pick => None,
            },
        }
    }

    /// Shows the selected annotation or the current tool settings in the color, size and style controls.
    fn sync_controls(&self) {
        let ivars = self.ivars();
        let selected = ivars.selected.get().and_then(|i| ivars.history.borrow().current().annotations.get(i).cloned());
        let tool = self.styled_tool();
        let (color, size, style) = match &selected {
            Some(a) => (a.color, a.size, a.style),
            None => (ivars.color.get(), ivars.size.get(), tool.map_or(0, |t| ivars.styles.get()[t.index()])),
        };
        if let Some(well) = ivars.color_well.get() {
            well.setColor(&NSColor::colorWithSRGBRed_green_blue_alpha(color.red, color.green, color.blue, color.alpha));
        }
        if let Some(popup) = ivars.size_popup.get() {
            popup.selectItemAtIndex(Size::ALL.iter().position(|s| *s == size).unwrap_or(0) as isize);
        }
        if let Some(popup) = ivars.style_popup.get() {
            let picking = selected.is_none() && ivars.pointer.get() == Pointer::Pick;
            let (styles, style) = if picking {
                (&measure::FORMATS[..], ivars.pick_format.get())
            } else {
                (tool.map_or(&[][..], Tool::styles), style)
            };
            popup.removeAllItems();
            let titles: Vec<_> = styles.iter().map(|s| NSString::from_str(s)).collect();
            popup.addItemsWithTitles(&NSArray::from_retained_slice(&titles));
            popup.setEnabled(!styles.is_empty());
            if !styles.is_empty() {
                popup.selectItemAtIndex(style.min(styles.len() - 1) as isize);
            }
            self.sync_style_toolbar_item(!styles.is_empty());
        }
    }

    /// Shows or hides the contextual Style toolbar item so tools without styles never show a blank dropdown.
    fn sync_style_toolbar_item(&self, visible: bool) {
        let Some(toolbar) = self.ivars().window.get().and_then(|w| w.toolbar()) else { return };
        let items = toolbar.items();
        let existing = items.iter().position(|item| item.itemIdentifier().to_string() == "style");
        match (visible, existing) {
            (true, None) => {
                if let Some(size_idx) = items.iter().position(|item| item.itemIdentifier().to_string() == "size") {
                    toolbar.insertItemWithItemIdentifier_atIndex(ns_string!("style"), (size_idx + 1) as isize);
                }
            }
            (false, Some(index)) => toolbar.removeItemAtIndex(index as isize),
            _ => {}
        }
    }

    /// Changes the selected annotation. Without a selection only the settings for new ones change.
    fn restyle(&self, change: impl FnOnce(&mut Annotation)) {
        let Some(index) = self.ivars().selected.get() else { return };
        let mut doc = self.doc();
        let Some(annotation) = doc.annotations.get_mut(index) else { return };
        change(annotation);
        annotation.extent = paint::extent(annotation, self.ivars().scale);
        self.apply(doc);
    }

    fn new_annotation(&self, tool: Tool, at: Point) -> Annotation {
        let ivars = self.ivars();
        let mut annotation =
            Annotation::new(tool, at, ivars.color.get(), ivars.size.get(), ivars.styles.get()[tool.index()]);
        annotation.extent = paint::extent(&annotation, ivars.scale);
        annotation
    }

    /// Mouse down on the canvas: grabs an annotation to move or starts a new one.
    fn press(&self, p: Point, clicks: isize) {
        let doc = self.doc();
        let tolerance = HIT_TOLERANCE * self.base_per_point();
        let hit = annotation::hit_test(&doc.annotations, p, tolerance);
        let text_hit = hit.map(|(i, _)| i).filter(|i| doc.annotations[*i].tool == Tool::Text);
        let pointer = self.ivars().pointer.get();
        if pointer == Pointer::Pick {
            return self.pick(p);
        }
        // A double click edits text with any tool, and with the text tool a single click does too.
        if let Some(index) = text_hit
            && (clicks >= 2 || pointer == Pointer::Draw(Tool::Text))
        {
            return self.edit_text(index);
        }
        // A drawing tool grabs only the selected annotation, otherwise drawing next to others would be impossible.
        let grab = match pointer {
            Pointer::Draw(_) => {
                self.ivars().selected.get().and_then(|i| doc.annotations[i].hit(p, tolerance).map(|g| (i, g)))
            }
            Pointer::Select | Pointer::Pick => hit,
        };
        if let Some((index, grip)) = grab {
            self.select(Some(index));
            let original = Box::new(doc.annotations[index].clone());
            let current = (*original).clone();
            *self.ivars().drag.borrow_mut() =
                Some(Drag::Move { index, grip, from: p, current, original, moved: false, snap: Snap::default() });
            return;
        }
        self.select(None);
        match pointer {
            Pointer::Select | Pointer::Pick => {}
            Pointer::Draw(Tool::Text) => self.add_text(p),
            Pointer::Draw(tool) => *self.ivars().drag.borrow_mut() = Some(Drag::Draw(self.new_annotation(tool, p))),
        }
        self.redraw_marks();
    }

    fn drag_to(&self, p: Point) {
        let mut started = None;
        let tolerance = HIT_TOLERANCE * self.base_per_point();
        let targets = |except: usize| {
            let doc = self.ivars().history.borrow();
            let doc = doc.current();
            let crop = doc.state.crop;
            let canvas = (Point::new(crop.x, crop.y), Point::new(crop.x + crop.width, crop.y + crop.height));
            let others = doc.annotations.iter().enumerate().filter(|(i, _)| *i != except).map(|(_, a)| a.bounds());
            std::iter::once(canvas).chain(others).collect::<Vec<_>>()
        };
        match self.ivars().drag.borrow_mut().as_mut() {
            None => return,
            Some(Drag::Draw(a)) => match a.tool {
                Tool::Pen | Tool::Highlighter => a.points.push(p),
                Tool::Text | Tool::Counter => a.points[0] = p,
                _ => a.points[1] = p,
            },
            Some(Drag::Move { index, grip, from, original, current, moved, snap }) => {
                *current = match *grip {
                    Grip::Body => {
                        let shifted = original.moved(p.x - from.x, p.y - from.y);
                        // Edges and center snap to the edges and centers of the canvas and other annotations.
                        *snap = annotation::snap(shifted.bounds(), &targets(*index), tolerance);
                        shifted.moved(snap.dx, snap.dy)
                    }
                    Grip::Point(i) => original.with_point(i, p),
                };
                if !*moved {
                    *moved = true;
                    started = Some(*index);
                }
            }
        }
        // The image without the moved annotation is drawn once, after that the layer on top draws it.
        if started.is_some() {
            self.ivars().hidden.set(started);
            self.refresh(false);
        }
        self.redraw_marks();
    }

    fn release(&self) {
        let Some(drag) = self.ivars().drag.take() else { return };
        let mut doc = self.doc();
        match drag {
            Drag::Draw(a) if a.tool == Tool::Ruler && a.is_degenerate() => {
                let rulers = self.edge_rulers(&a, &doc);
                if rulers.is_empty() {
                    return self.redraw_marks();
                }
                doc.annotations.extend(rulers);
            }
            Drag::Draw(a) if !a.is_degenerate() => {
                doc.annotations.push(a);
                self.ivars().selected.set(Some(doc.annotations.len() - 1));
            }
            Drag::Move { index, current, moved: true, .. } => {
                doc.annotations[index] = current;
                self.ivars().hidden.set(None);
            }
            _ => return self.redraw_marks(),
        }
        self.apply(doc);
        self.sync_controls();
    }

    /// Ruler click without dragging: two rulers, across and along, between the edges of the flat area under the point.
    fn edge_rulers(&self, click: &Annotation, doc: &Doc) -> Vec<Annotation> {
        let base = self.base(doc);
        let crop = doc.state.crop;
        let (left, top) = (crop.x as usize, crop.y as usize);
        let (right, bottom) = (left + crop.width as usize, top + crop.height as usize);
        let p = click.points[0];
        let x = (p.x.floor().max(0.0) as usize).clamp(left, right - 1);
        let y = (p.y.floor().max(0.0) as usize).clamp(top, bottom - 1);
        let ruler = |from: Point, to: Point| Annotation { points: vec![from, to], ..click.clone() };
        let mut rulers = Vec::new();
        if let Some(row) = measure::row(&base, y) {
            let (start, end) = measure::span(&row[left..right], x - left);
            let y = y as f64 + 0.5;
            rulers.push(ruler(Point::new((left + start) as f64, y), Point::new((left + end + 1) as f64, y)));
        }
        if let Some(column) = measure::column(&base, x) {
            let (start, end) = measure::span(&column[top..bottom], y - top);
            let x = x as f64 + 0.5;
            rulers.push(ruler(Point::new(x, (top + start) as f64), Point::new(x, (top + end + 1) as f64)));
        }
        rulers
    }

    /// Output pixel under a base point.
    fn output_pixel(&self, p: Point) -> (usize, usize) {
        let state = self.state();
        let layout = self.ivars().layout.get();
        let x = (p.x - state.crop.x) * state.width / state.crop.width + layout.content.0;
        let y = (p.y - state.crop.y) * state.height / state.crop.height + layout.content.1;
        ((x.max(0.0) as usize).min(layout.width as usize - 1), (y.max(0.0) as usize).min(layout.height as usize - 1))
    }

    /// Color picker over the canvas: remembers the color under the mouse for the frame next to it.
    fn hover(&self, p: Option<Point>) {
        if self.ivars().pointer.get() != Pointer::Pick {
            return;
        }
        let sampled = p.and_then(|p| {
            let (x, y) = self.output_pixel(p);
            measure::pixel(&self.rendered(), x, y).map(|color| (p, color))
        });
        if sampled.is_some() {
            NSCursor::crosshairCursor().set();
        }
        self.ivars().hover.set(sampled);
        self.redraw_marks();
    }

    /// Copies the color of the pixel under the point in the selected format.
    fn pick(&self, p: Point) {
        let (x, y) = self.output_pixel(p);
        let Some(color) = measure::pixel(&self.rendered(), x, y) else { return NSBeep() };
        let text = measure::format(color, self.ivars().pick_format.get());
        let pasteboard = NSPasteboard::generalPasteboard();
        pasteboard.clearContents();
        // SAFETY: the system pasteboard type constant lives for the whole process.
        pasteboard.setString_forType(&NSString::from_str(&text), unsafe { NSPasteboardTypeString });
        if let Some(screen) = self.window().screen() {
            preview::popup_on(self.mtm(), &format!("Copied {text}"), &screen);
        }
    }

    /// Waits for an area screenshot and places it on the canvas. The screenshot is not copied or saved.
    fn add_capture(&self) {
        ADD_TARGET.set(Some(Weak::new(self)));
        output::route_next(output::Route::Editor);
        if !overlay::select(self.mtm(), overlay::Mode::Region) {
            output::cancel_route();
        }
    }

    /// Places the screenshot in the middle of the visible area. Pixel density is matched to the base,
    /// and a screenshot that is too large is scaled down to fit.
    fn place(&self, image: CFRetained<CGImage>, capture_scale: f64) {
        let mut doc = self.doc();
        let crop = doc.state.crop;
        let density = self.ivars().scale / capture_scale;
        let (width, height) =
            (CGImage::width(Some(&image)) as f64 * density, CGImage::height(Some(&image)) as f64 * density);
        let fit = (crop.width * 0.9 / width).min(crop.height * 0.9 / height).min(1.0);
        let (width, height) = (width * fit, height * fit);
        let center = Point::new(crop.x + crop.width / 2.0, crop.y + crop.height / 2.0);
        let mut placed = self.new_annotation(Tool::Image, Point::new(center.x - width / 2.0, center.y - height / 2.0));
        placed.points[1] = Point::new(center.x + width / 2.0, center.y + height / 2.0);
        placed.image = self.keep(image);
        doc.annotations.push(placed);
        self.choose(Pointer::Select);
        self.ivars().selected.set(Some(doc.annotations.len() - 1));
        self.apply(doc);
        self.sync_controls();
        NSApplication::sharedApplication(self.mtm()).activate();
        self.window().makeKeyAndOrderFront(None);
    }

    /// Two-frame GIF, one second each: with and without annotations.
    fn export_gif(&self) {
        let doc = self.doc();
        let plain = Doc { annotations: Vec::new(), ..doc.clone() };
        let plain = present(&self.ivars().images.borrow(), &plain, None, self.ivars().scale);
        let (Some((plain, _)), false) = (plain, doc.annotations.is_empty()) else { return NSBeep() };
        let panel = NSSavePanel::savePanel(self.mtm());
        panel.setNameFieldStringValue(&NSString::from_str(&format!("{}.gif", self.window().title())));
        panel.setCanCreateDirectories(true);
        if panel.runModal() != NSModalResponseOK {
            return;
        }
        let Some(path) = panel.URL().and_then(|url| url.path()) else { return };
        let gif = output::encode_gif(&[&self.rendered(), &plain], 1.0);
        if let Err(err) = gif
            .ok_or_else(|| std::io::Error::other("encoding failed"))
            .and_then(|bytes| std::fs::write(path.to_string(), bytes))
        {
            let alert = NSAlert::new(self.mtm());
            alert.setMessageText(ns_string!("Couldn't export the GIF"));
            alert.setInformativeText(&NSString::from_str(&err.to_string()));
            alert.runModal();
        }
    }

    /// Shows the backdrop settings under the toolbar button.
    fn show_backdrop(&self, item: &NSToolbarItem) {
        let popover = self.ivars().backdrop_popover.get_or_init(|| self.backdrop_popover());
        self.sync_backdrop_controls();
        popover.showRelativeToToolbarItem(item);
    }

    fn backdrop_popover(&self) -> Retained<NSPopover> {
        let mtm = self.mtm();
        let target: &AnyObject = self.as_ref();
        let changed = Some(sel!(backdropChanged:));
        let slider = |max: f64| {
            let slider = unsafe {
                NSSlider::sliderWithValue_minValue_maxValue_target_action(0.0, 0.0, max, Some(target), changed, mtm)
            };
            slider.setContinuous(true);
            slider.widthAnchor().constraintEqualToConstant(164.0).setActive(true);
            slider
        };
        let value_label = || {
            let field = NSTextField::labelWithString(ns_string!("0 pt"), mtm);
            field.setFont(Some(&glass::tabular_font(12.0)));
            field.setTextColor(Some(&NSColor::secondaryLabelColor()));
            field.setAlignment(NSTextAlignment::Right);
            field.widthAnchor().constraintEqualToConstant(42.0).setActive(true);
            field
        };
        let slider_row = |s: &NSSlider, v: &NSTextField| {
            let stack = NSStackView::stackViewWithViews(&NSArray::from_retained_slice(&[view(s), view(v)]), mtm);
            stack.setSpacing(8.0);
            view(&stack)
        };
        let checkbox = |title: &str| unsafe {
            NSButton::checkboxWithTitle_target_action(&NSString::from_str(title), Some(target), changed, mtm)
        };
        let button = |title: &str, action: Sel| unsafe {
            NSButton::buttonWithTitle_target_action(&NSString::from_str(title), Some(target), Some(action), mtm)
        };
        let kind = popup(mtm, self, 112.0, &backdrop::KINDS, sel!(backdropChanged:));
        let aspects: Vec<_> = backdrop::ASPECTS.iter().map(|(title, _)| *title).collect();
        let aspect = popup(mtm, self, 112.0, &aspects, sel!(backdropChanged:));
        let color =
            NSColorWell::initWithFrame(NSColorWell::alloc(mtm), NSRect::new(NSPoint::ZERO, NSSize::new(36.0, 24.0)));
        color.setColorWellStyle(NSColorWellStyle::Minimal);
        color.setHidden(true);
        unsafe {
            color.setTarget(Some(target));
            color.setAction(changed);
        }
        let randomize = button("Randomize", sel!(randomizeBackdrop:));
        let reverse = button("Reverse", sel!(reverseBackdrop:));
        let enabled = checkbox("Show backdrop");
        enabled.setFont(Some(&assets::semibold_font(13.0)));
        let controls = BackdropControls {
            enabled,
            kind,
            color,
            randomize,
            reverse,
            padding: slider(160.0),
            padding_value: value_label(),
            shadow: slider(1.0),
            shadow_value: value_label(),
            radius: slider(40.0),
            radius_value: value_label(),
            outer_radius: slider(40.0),
            outer_radius_value: value_label(),
            inset: slider(80.0),
            inset_value: value_label(),
            aspect,
            auto_crop: checkbox("Trim plain edges"),
        };
        let fill_row = NSStackView::stackViewWithViews(
            &NSArray::from_retained_slice(&[
                view(&controls.kind),
                view(&controls.color),
                view(&controls.randomize),
                view(&controls.reverse),
            ]),
            mtm,
        );
        fill_row.setSpacing(6.0);
        let separator = NSBox::new(mtm);
        separator.setBoxType(NSBoxType::Separator);
        let label = |text: &str| view(&NSTextField::labelWithString(&NSString::from_str(text), mtm));
        let empty = || view(&NSView::new(mtm));
        let rows = [
            [view(&controls.enabled), empty()],
            [view(&separator), empty()],
            [label("Background"), view(&fill_row)],
            [label("Padding"), slider_row(&controls.padding, &controls.padding_value)],
            [label("Shadow"), slider_row(&controls.shadow, &controls.shadow_value)],
            [label("Corners"), slider_row(&controls.radius, &controls.radius_value)],
            [label("Outer corners"), slider_row(&controls.outer_radius, &controls.outer_radius_value)],
            [label("Inset"), slider_row(&controls.inset, &controls.inset_value)],
            [label("Aspect ratio"), view(&controls.aspect)],
            [empty(), view(&controls.auto_crop)],
        ];
        let rows: Vec<_> = rows.iter().map(|row| NSArray::from_retained_slice(row)).collect();
        let grid = NSGridView::gridViewWithViews(&NSArray::from_retained_slice(&rows), mtm);
        grid.setRowSpacing(10.0);
        grid.setColumnSpacing(12.0);
        grid.setYPlacement(NSGridCellPlacement::Center);
        grid.columnAtIndex(0).setXPlacement(NSGridCellPlacement::Trailing);
        // Header toggle and hairline separator span both columns.
        grid.mergeCellsInHorizontalRange_verticalRange(
            objc2_foundation::NSRange::new(0, 2),
            objc2_foundation::NSRange::new(0, 1),
        );
        grid.cellAtColumnIndex_rowIndex(0, 0).setXPlacement(NSGridCellPlacement::Leading);
        grid.mergeCellsInHorizontalRange_verticalRange(
            objc2_foundation::NSRange::new(0, 2),
            objc2_foundation::NSRange::new(1, 1),
        );
        grid.cellAtColumnIndex_rowIndex(0, 1).setXPlacement(NSGridCellPlacement::Fill);
        grid.setFrameSize(grid.fittingSize());
        let container = NSView::initWithFrame(
            NSView::alloc(mtm),
            NSRect::new(NSPoint::ZERO, NSSize::new(grid.fittingSize().width + 32.0, grid.fittingSize().height + 32.0)),
        );
        grid.setFrameOrigin(NSPoint::new(16.0, 16.0));
        container.addSubview(&grid);
        let _ = self.ivars().backdrop_controls.set(controls);

        let controller = NSViewController::new(mtm);
        controller.setView(&container);
        let popover = NSPopover::new(mtm);
        popover.setContentViewController(Some(&controller));
        popover.setBehavior(NSPopoverBehavior::Transient);
        popover
    }

    /// Shows the current backdrop settings in the popover, or the last ones if it is off.
    fn sync_backdrop_controls(&self) {
        let Some(controls) = self.ivars().backdrop_controls.get() else { return };
        let current = self.doc().backdrop;
        let backdrop = current.unwrap_or(self.ivars().last_backdrop.get());
        let on = |flag: bool| if flag { NSControlStateValueOn } else { NSControlStateValueOff };
        controls.enabled.setState(on(current.is_some()));
        controls.kind.selectItemAtIndex(backdrop.fill.kind() as isize);
        let is_solid = matches!(backdrop.fill, Fill::Solid(_));
        let has_variants = matches!(backdrop.fill, Fill::Linear(..) | Fill::Mesh(_));
        if let Fill::Solid(c) = backdrop.fill {
            controls.color.setColor(&NSColor::colorWithSRGBRed_green_blue_alpha(c.red, c.green, c.blue, 1.0));
        }
        controls.color.setHidden(!is_solid);
        controls.randomize.setHidden(!has_variants);
        controls.reverse.setHidden(!has_variants);
        controls.padding.setDoubleValue(backdrop.padding);
        controls.padding_value.setStringValue(&NSString::from_str(&format!("{:.0} pt", backdrop.padding)));
        controls.shadow.setDoubleValue(backdrop.shadow);
        controls.shadow_value.setStringValue(&NSString::from_str(&format!("{:.0}%", backdrop.shadow * 100.0)));
        controls.radius.setDoubleValue(backdrop.radius);
        controls.radius_value.setStringValue(&NSString::from_str(&format!("{:.0} pt", backdrop.radius)));
        controls.outer_radius.setDoubleValue(backdrop.outer_radius);
        controls.outer_radius_value.setStringValue(&NSString::from_str(&format!("{:.0} pt", backdrop.outer_radius)));
        controls.inset.setDoubleValue(backdrop.inset);
        controls.inset_value.setStringValue(&NSString::from_str(&format!("{:.0} pt", backdrop.inset)));
        controls.aspect.selectItemAtIndex(backdrop.aspect as isize);
        controls.auto_crop.setState(on(backdrop.auto_crop));
    }

    /// Builds the backdrop from the popover controls. Any edit except the checkbox itself turns the backdrop on.
    fn backdrop_changed(&self, sender: &AnyObject) {
        let Some(controls) = self.ivars().backdrop_controls.get() else { return };
        let toggled = std::ptr::eq(sender, controls.enabled.as_ref() as &AnyObject);
        let previous = self.doc().backdrop.unwrap_or(self.ivars().last_backdrop.get());
        let kind = controls.kind.indexOfSelectedItem().max(0) as usize;
        let white = Color { red: 1.0, green: 1.0, blue: 1.0, alpha: 1.0 };
        let solid = color_of(&controls.color.color()).unwrap_or(white);
        let fill = match previous.fill {
            Fill::Solid(_) if kind == previous.fill.kind() => Fill::Solid(solid),
            fill if kind == fill.kind() => fill,
            _ => Fill::of_kind(kind, solid),
        };
        let backdrop = Backdrop {
            fill,
            padding: controls.padding.doubleValue().round(),
            shadow: (controls.shadow.doubleValue() * 100.0).round() / 100.0,
            radius: controls.radius.doubleValue().round(),
            outer_radius: controls.outer_radius.doubleValue().round(),
            inset: controls.inset.doubleValue().round(),
            aspect: controls.aspect.indexOfSelectedItem().max(0) as usize,
            auto_crop: controls.auto_crop.state() == NSControlStateValueOn,
        };
        let enabled = !toggled || controls.enabled.state() == NSControlStateValueOn;
        self.set_backdrop(enabled.then_some(backdrop));
    }

    fn change_fill(&self, change: impl FnOnce(Fill) -> Fill) {
        let backdrop = self.doc().backdrop.unwrap_or(self.ivars().last_backdrop.get());
        self.set_backdrop(Some(Backdrop { fill: change(backdrop.fill), ..backdrop }));
    }

    /// Sets the backdrop. While a slider is dragged, the edit replaces the previous one instead of adding an undo step.
    fn set_backdrop(&self, backdrop: Option<Backdrop>) {
        if let Some(backdrop) = backdrop {
            self.ivars().last_backdrop.set(backdrop);
        }
        let doc = Doc { backdrop, ..self.doc() };
        let dragging = NSApplication::sharedApplication(self.mtm())
            .currentEvent()
            .is_some_and(|event| event.r#type() == NSEventType::LeftMouseDragged);
        if dragging {
            self.ivars().history.borrow_mut().amend(doc);
            self.refresh(false);
        } else {
            self.apply(doc);
        }
        self.sync_backdrop_controls();
    }

    fn delete_selected(&self) -> bool {
        let Some(index) = self.ivars().selected.get() else { return false };
        let mut doc = self.doc();
        if index < doc.annotations.len() {
            doc.annotations.remove(index);
        }
        self.select(None);
        self.apply(doc);
        true
    }

    fn add_text(&self, at: Point) {
        let Some(text) = self.ask_text("Add Text", "") else { return };
        let mut annotation = self.new_annotation(Tool::Text, at);
        annotation.text = text;
        annotation.extent = paint::extent(&annotation, self.ivars().scale);
        let mut doc = self.doc();
        doc.annotations.push(annotation);
        self.ivars().selected.set(Some(doc.annotations.len() - 1));
        self.apply(doc);
        self.sync_controls();
    }

    /// Edits text. Empty text deletes the annotation.
    fn edit_text(&self, index: usize) {
        let mut doc = self.doc();
        let Some(current) = doc.annotations.get(index).map(|a| a.text.clone()) else { return };
        self.select(Some(index));
        let Some(text) = self.ask_text("Edit Text", &current) else { return };
        if text.trim().is_empty() {
            doc.annotations.remove(index);
            self.ivars().selected.set(None);
        } else {
            let annotation = &mut doc.annotations[index];
            annotation.text = text;
            annotation.extent = paint::extent(annotation, self.ivars().scale);
        }
        self.apply(doc);
        self.sync_controls();
    }

    /// Asks for text. None means cancel, or an empty string where there was no text yet.
    fn ask_text(&self, title: &str, initial: &str) -> Option<String> {
        let mtm = self.mtm();
        let field = NSTextField::textFieldWithString(&NSString::from_str(initial), mtm);
        field.setFrameSize(NSSize::new(280.0, 22.0));
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str(title));
        alert.setAccessoryView(Some(&field));
        alert.addButtonWithTitle(ns_string!("OK"));
        alert.addButtonWithTitle(ns_string!("Cancel"));
        alert.window().setInitialFirstResponder(Some(&field));
        if alert.runModal() != NSAlertFirstButtonReturn {
            return None;
        }
        let text = field.stringValue().to_string();
        if text.trim().is_empty() && initial.is_empty() { None } else { Some(text) }
    }

    /// Draws the annotation under the mouse and the selection frame in the layer over the canvas.
    /// `size` is the layer size, its origin is at the top left.
    fn draw_marks(&self, size: NSSize) {
        let history = self.ivars().history.borrow();
        let doc = history.current();
        // Subtle crisp outline so dark screenshots on dark stage (or white on light) never blend into the canvas.
        if doc.backdrop.is_none() {
            let line = 1.0 / self.scroll().magnification().max(0.25);
            let frame = NSBezierPath::bezierPathWithRect(NSRect::new(
                NSPoint::new(line / 2.0, line / 2.0),
                NSSize::new((size.width - line).max(0.0), (size.height - line).max(0.0)),
            ));
            frame.setLineWidth(line);
            NSColor::separatorColor().setStroke();
            frame.stroke();
        }
        let (crop, state) = (doc.state.crop, doc.state);
        let layout = self.ivars().layout.get();
        // Layer points, backdrop canvas pixels, screenshot pixels and base pixels.
        let transform = NSAffineTransform::transform();
        transform.scaleXBy_yBy(size.width / layout.width, size.height / layout.height);
        transform.translateXBy_yBy(layout.content.0, layout.content.1);
        transform.scaleXBy_yBy(state.width / crop.width, state.height / crop.height);
        transform.translateXBy_yBy(-crop.x, -crop.y);
        NSGraphicsContext::saveGraphicsState_class();
        transform.concat();

        let scale = self.ivars().scale;
        let images = self.ivars().images.borrow();
        let drag = self.ivars().drag.borrow();
        let marked = match drag.as_ref() {
            Some(Drag::Draw(a)) => {
                let number = doc.annotations.iter().filter(|a| a.tool == Tool::Counter).count() + 1;
                paint::draw_one(a, number, None, &images, scale, Mode::Live);
                None
            }
            Some(Drag::Move { index, current, moved, snap, .. }) => {
                if *moved {
                    let base = self.base(doc);
                    let number = paint::number(&doc.annotations, *index);
                    paint::draw_one(current, number, Some(&base), &images, scale, Mode::Final);
                    guides(*snap, crop, self.base_per_point());
                }
                Some(current)
            }
            None => self.ivars().selected.get().and_then(|i| doc.annotations.get(i)),
        };
        if let Some(annotation) = marked {
            handles(annotation, self.base_per_point(), scale);
        }
        if let Some((p, color)) = self.ivars().hover.get() {
            swatch(p, color, self.ivars().pick_format.get(), self.base_per_point());
        }
        NSGraphicsContext::restoreGraphicsState_class();
    }

    fn rendered(&self) -> CFRetained<CGImage> {
        self.ivars().rendered.borrow().clone()
    }

    fn copy(&self) {
        output::copy_in_background(self.rendered(), self.ivars().scale);
        if let Some(screen) = self.window().screen() {
            preview::popup_on(self.mtm(), "Copied to clipboard", &screen);
        }
    }

    fn save(&self) {
        let (image, scale, shot) = (self.rendered(), self.ivars().scale, self.ivars().shot.clone());
        output::in_background(move || {
            if let Err(err) = output::save(&Settings::load().directory, &image, scale, shot.as_ref(), None) {
                eprintln!("kadro: failed to save screenshot: {err}");
            }
        });
        if let Some(screen) = self.window().screen() {
            preview::popup_on(self.mtm(), "Saved", &screen);
        }
    }

    fn save_as(&self) {
        let panel = NSSavePanel::savePanel(self.mtm());
        panel.setNameFieldStringValue(&NSString::from_str(&format!("{}.png", self.window().title())));
        panel.setCanCreateDirectories(true);
        if panel.runModal() != NSModalResponseOK {
            return;
        }
        let Some(path) = panel.URL().and_then(|url| url.path()) else { return };
        let path = std::path::PathBuf::from(path.to_string());
        if let Err(err) = output::write_to(&path, &self.rendered(), self.ivars().scale) {
            let alert = NSAlert::new(self.mtm());
            alert.setMessageText(ns_string!("Couldn't save the image"));
            alert.setInformativeText(&NSString::from_str(&format!("{err}. Use .png, .jpg or .heic.")));
            alert.runModal();
        }
    }

    fn print(&self) {
        let view = self.ivars().image_view.get().expect("built with the window");
        NSPrintOperation::printOperationWithView(view).runOperation();
    }

    /// Asks for a new size. Width and height are linked by aspect ratio.
    fn ask_size(&self) {
        let mtm = self.mtm();
        let doc = self.doc();
        let state = doc.state;
        let field = |value: f64| {
            let field = NSTextField::textFieldWithString(&NSString::from_str(&format!("{value}")), mtm);
            field.setFont(Some(&glass::tabular_font(13.0)));
            field.setFrameSize(NSSize::new(84.0, 22.0));
            unsafe { field.setDelegate(Some(ProtocolObject::from_ref(self))) };
            field
        };
        let (width, height) = (field(state.width), field(state.height));
        let times = NSTextField::labelWithString(ns_string!("×"), mtm);
        let unit = NSTextField::labelWithString(ns_string!("px"), mtm);
        let row = NSStackView::stackViewWithViews(
            &NSArray::from_retained_slice(&[view(&width), view(&times), view(&height), view(&unit)]),
            mtm,
        );
        row.setFrameSize(row.fittingSize());
        *self.ivars().size_fields.borrow_mut() = Some((width.clone(), height));

        let alert = NSAlert::new(mtm);
        alert.setMessageText(ns_string!("Resize"));
        alert.setInformativeText(ns_string!("The aspect ratio stays the same."));
        alert.setAccessoryView(Some(&row));
        alert.addButtonWithTitle(ns_string!("Resize"));
        alert.addButtonWithTitle(ns_string!("Cancel"));
        alert.window().setInitialFirstResponder(Some(&width));
        let response = alert.runModal();
        self.ivars().size_fields.borrow_mut().take();
        if response == NSAlertFirstButtonReturn {
            match parse(&width) {
                Some(value) => self.apply(Doc { state: state.resized(value), ..doc }),
                None => NSBeep(),
            }
        }
    }

    /// Esc clears the selection, and without one copies, saves or just closes, as chosen in settings.
    fn escape(&self) {
        if self.ivars().selected.get().is_some() {
            return self.select(None);
        }
        match Settings::load().esc_action {
            EscAction::Copy => self.copy(),
            EscAction::Save => self.save(),
            EscAction::Close => {}
        }
        self.window().close();
    }

    /// Keys with ⌘. The window has no menu, so shortcuts are handled here.
    fn key_equivalent(&self, event: &NSEvent) -> bool {
        let flags = event.modifierFlags();
        if !flags.contains(NSEventModifierFlags::Command) {
            return false;
        }
        let shift = flags.contains(NSEventModifierFlags::Shift);
        match event.keyCode() {
            keys::Z if shift => self.redo(),
            keys::Z => self.undo(),
            keys::C => self.copy(),
            keys::S if shift => self.save_as(),
            keys::S => self.save(),
            keys::P => self.print(),
            keys::EQUAL => self.zoom_by(ZOOM_STEP),
            keys::MINUS => self.zoom_by(1.0 / ZOOM_STEP),
            keys::ZERO => self.zoom_actual(),
            keys::NINE => self.fit(),
            keys::W => self.window().close(),
            _ => return false,
        }
        true
    }
}

/// Selection frame and handles on its points. Sizes are in screen points at any zoom.
fn handles(annotation: &Annotation, base_per_point: f64, scale: f64) {
    let (min, max) = annotation.bounds();
    let pad = 4.0 * base_per_point
        + if matches!(annotation.tool, Tool::Pen | Tool::Highlighter) {
            annotation.size.stroke() * scale * 2.0
        } else {
            0.0
        };
    let frame = NSRect::new(
        NSPoint::new(min.x - pad, min.y - pad),
        NSSize::new(max.x - min.x + 2.0 * pad, max.y - min.y + 2.0 * pad),
    );
    if !annotation.tool.is_two_point() || !matches!(annotation.tool, Tool::Arrow | Tool::Line) {
        let border = NSBezierPath::bezierPathWithRect(frame);
        border.setLineWidth(base_per_point);
        let dash = [4.0 * base_per_point, 3.0 * base_per_point];
        // SAFETY: the two-length array lives until the end of the call.
        unsafe { border.setLineDash_count_phase(dash.as_ptr(), 2, 0.0) };
        NSColor::controlAccentColor().setStroke();
        border.stroke();
    }
    if annotation.tool.is_two_point() {
        let radius = 4.5 * base_per_point;
        for p in &annotation.points {
            let knob = NSBezierPath::bezierPathWithOvalInRect(NSRect::new(
                NSPoint::new(p.x - radius, p.y - radius),
                NSSize::new(2.0 * radius, 2.0 * radius),
            ));
            knob.setLineWidth(1.5 * base_per_point);
            NSColor::whiteColor().setFill();
            knob.fill();
            NSColor::controlAccentColor().setStroke();
            knob.stroke();
        }
    }
}

/// Lines the moved annotation snapped to, across the whole visible area.
fn guides(snap: Snap, crop: PixelRect, base_per_point: f64) {
    let path = NSBezierPath::bezierPath();
    if let Some(x) = snap.x {
        path.moveToPoint(NSPoint::new(x, crop.y));
        path.lineToPoint(NSPoint::new(x, crop.y + crop.height));
    }
    if let Some(y) = snap.y {
        path.moveToPoint(NSPoint::new(crop.x, y));
        path.lineToPoint(NSPoint::new(crop.x + crop.width, y));
    }
    path.setLineWidth(base_per_point);
    NSColor::systemPinkColor().setStroke();
    path.stroke();
}

/// Square with the color under the picker and its value next to the mouse. Sizes are in screen points.
fn swatch(p: Point, color: [u8; 3], format: usize, base_per_point: f64) {
    let [red, green, blue] = color.map(|c| f64::from(c) / 255.0);
    let side = 28.0 * base_per_point;
    let at = NSPoint::new(p.x + 16.0 * base_per_point, p.y + 16.0 * base_per_point);
    let square = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
        NSRect::new(at, NSSize::new(side, side)),
        4.0 * base_per_point,
        4.0 * base_per_point,
    );
    NSColor::colorWithSRGBRed_green_blue_alpha(red, green, blue, 1.0).setFill();
    square.fill();
    square.setLineWidth(2.0 * base_per_point);
    NSColor::whiteColor().setStroke();
    square.stroke();
    let font = objc2_app_kit::NSFont::monospacedSystemFontOfSize_weight(12.0 * base_per_point, 0.0);
    let white = NSColor::whiteColor();
    // SAFETY: the keys are system text attribute constants, they live for the whole process.
    let keys = unsafe { [objc2_app_kit::NSFontAttributeName, objc2_app_kit::NSForegroundColorAttributeName] };
    let attributes = objc2_foundation::NSDictionary::<NSString, AnyObject>::from_slices(
        &keys,
        &[&*font as &AnyObject, &*white as &AnyObject],
    );
    let label = NSString::from_str(&measure::format(color, format));
    let size = unsafe { objc2_app_kit::NSStringDrawing::sizeWithAttributes(&*label, Some(&attributes)) };
    let pad = 4.0 * base_per_point;
    let plate = NSRect::new(
        NSPoint::new(at.x + side + 6.0 * base_per_point, at.y + (side - size.height) / 2.0 - pad / 2.0),
        NSSize::new(size.width + 2.0 * pad, size.height + pad),
    );
    NSColor::colorWithWhite_alpha(0.1, 0.85).setFill();
    NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(plate, pad, pad).fill();
    let text_at = NSPoint::new(plate.origin.x + pad, plate.origin.y + pad / 2.0);
    unsafe { objc2_app_kit::NSStringDrawing::drawAtPoint_withAttributes(&*label, text_at, Some(&attributes)) };
}

fn view(view: &NSView) -> Retained<NSView> {
    view.retain()
}

struct CanvasIvars {
    editor: Weak<Editor>,
    overlay: OnceCell<Retained<CropOverlay>>,
    cropping: Cell<bool>,
    start: Cell<Option<NSPoint>>,
    selection: Cell<Option<NSRect>>,
}

define_class!(
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = CanvasIvars]
    struct Canvas;

    impl Canvas {
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            if self.ivars().cropping.get() {
                self.ivars().start.set(Some(self.point(event)));
                self.ivars().selection.set(None);
                self.sync_crop_hud();
                self.redraw_overlay();
            } else if let Some(editor) = self.ivars().editor.load() {
                editor.press(editor.to_base(self.point(event)), event.clickCount());
            }
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            if let Some(editor) = self.ivars().editor.load() {
                editor.hover(Some(editor.to_base(self.point(event))));
            }
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            if let Some(editor) = self.ivars().editor.load() {
                editor.hover(None);
            }
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            let Some(start) = self.ivars().start.get() else {
                if let Some(editor) = self.ivars().editor.load() {
                    editor.drag_to(editor.to_base(self.point(event)));
                }
                return;
            };
            let end = self.point(event);
            let rect = NSRect::new(
                NSPoint::new(start.x.min(end.x), start.y.min(end.y)),
                NSSize::new((start.x - end.x).abs(), (start.y - end.y).abs()),
            );
            self.ivars().selection.set(Some(rect));
            self.sync_crop_hud();
            self.redraw_overlay();
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, _event: &NSEvent) {
            if self.ivars().start.take().is_none()
                && let Some(editor) = self.ivars().editor.load()
            {
                editor.release();
            }
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            let Some(editor) = self.ivars().editor.load() else { return };
            let plain = !event.modifierFlags().intersects(
                NSEventModifierFlags::Command | NSEventModifierFlags::Control | NSEventModifierFlags::Option,
            );
            let key = event.keyCode();
            match key {
                keys::ESCAPE if self.ivars().cropping.get() => self.set_cropping(false),
                keys::ESCAPE => editor.escape(),
                keys::RETURN | keys::ENTER if self.ivars().cropping.get() => {
                    self.commit_crop();
                }
                keys::DELETE | keys::FORWARD_DELETE if editor.delete_selected() => {}
                keys::C if plain => self.set_cropping(!self.ivars().cropping.get()),
                _ if plain && PALETTE.iter().any(|(.., k)| *k == key) => {
                    if let Some((pointer, ..)) = PALETTE.iter().find(|(.., k)| *k == key) {
                        editor.choose(*pointer);
                    }
                }
                _ => unsafe { msg_send![super(self), keyDown: event] },
            }
        }

        #[unsafe(method(performKeyEquivalent:))]
        fn perform_key_equivalent(&self, event: &NSEvent) -> bool {
            let handled = self.ivars().editor.load().is_some_and(|editor| editor.key_equivalent(event));
            handled || unsafe { msg_send![super(self), performKeyEquivalent: event] }
        }

        // ⌘ + scroll wheel always zooms, the plain wheel only if chosen in settings.
        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            let command = event.modifierFlags().contains(NSEventModifierFlags::Command);
            match self.ivars().editor.load() {
                Some(editor) if command || Settings::load().scroll_zoom => {
                    let step = if event.hasPreciseScrollingDeltas() { 0.01 } else { 0.1 };
                    let factor = (event.scrollingDeltaY() * step).exp();
                    editor.zoom_to(editor.scroll().magnification() * factor, self.point(event));
                }
                _ => unsafe { msg_send![super(self), scrollWheel: event] },
            }
        }
    }
);

impl Canvas {
    fn point(&self, event: &NSEvent) -> NSPoint {
        let p = self.convertPoint_fromView(event.locationInWindow(), None);
        let size = self.bounds().size;
        NSPoint::new(p.x.clamp(0.0, size.width), p.y.clamp(0.0, size.height))
    }

    fn magnification(&self) -> f64 {
        self.ivars().editor.load().map_or(1.0, |e| e.scroll().magnification())
    }

    fn set_cropping(&self, cropping: bool) {
        self.ivars().cropping.set(cropping);
        self.ivars().start.set(None);
        self.ivars().selection.set(None);
        self.sync_crop_hud();
        self.redraw_overlay();
    }

    fn commit_crop(&self) {
        if let Some(selection) = self.ivars().selection.get().filter(|s| s.size.width >= 2.0 && s.size.height >= 2.0)
            && let Some(editor) = self.ivars().editor.load()
        {
            self.set_cropping(false);
            editor.crop_to(selection);
        }
    }

    fn sync_crop_hud(&self) {
        if let Some(editor) = self.ivars().editor.load() {
            editor.sync_crop_hud(self.ivars().cropping.get(), self.ivars().selection.get());
        }
    }

    fn redraw_overlay(&self) {
        if let Some(overlay) = self.ivars().overlay.get() {
            overlay.setNeedsDisplay(true);
        }
    }
}

struct OverlayIvars {
    canvas: Weak<Canvas>,
}

define_class!(
    /// Dimming and crop frame over the image. The mouse passes through it to the canvas.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = OverlayIvars]
    struct CropOverlay;

    impl CropOverlay {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            let Some(canvas) = self.ivars().canvas.load() else { return };
            if !canvas.ivars().cropping.get() {
                return;
            }
            NSColor::colorWithWhite_alpha(0.0, 0.48).setFill();
            NSRectFill(self.bounds());
            if let Some(selection) = canvas.ivars().selection.get() {
                let unit = 1.0 / canvas.magnification().max(0.25);
                NSRectFillUsingOperation(selection, NSCompositingOperation::Clear);

                // Rule-of-thirds guides for framing precision.
                if selection.size.width > 36.0 * unit && selection.size.height > 36.0 * unit {
                    let thirds = NSBezierPath::bezierPath();
                    for step in [1.0 / 3.0, 2.0 / 3.0] {
                        let x = selection.origin.x + selection.size.width * step;
                        thirds.moveToPoint(NSPoint::new(x, selection.origin.y));
                        thirds.lineToPoint(NSPoint::new(x, selection.origin.y + selection.size.height));
                        let y = selection.origin.y + selection.size.height * step;
                        thirds.moveToPoint(NSPoint::new(selection.origin.x, y));
                        thirds.lineToPoint(NSPoint::new(selection.origin.x + selection.size.width, y));
                    }
                    thirds.setLineWidth(unit);
                    NSColor::colorWithWhite_alpha(1.0, 0.32).setStroke();
                    thirds.stroke();
                }

                NSColor::whiteColor().setStroke();
                let border = NSBezierPath::bezierPathWithRect(selection);
                border.setLineWidth(unit);
                border.stroke();

                // Crisp corner L-brackets matching macOS Preview & Photos.
                let arm = (12.0 * unit).min(selection.size.width / 3.0).min(selection.size.height / 3.0);
                if arm > 2.0 * unit {
                    let corners = NSBezierPath::bezierPath();
                    let (x0, y0) = (selection.origin.x, selection.origin.y);
                    let (x1, y1) = (x0 + selection.size.width, y0 + selection.size.height);
                    for (cx, cy, dx, dy) in [
                        (x0, y0, arm, arm),
                        (x1, y0, -arm, arm),
                        (x0, y1, arm, -arm),
                        (x1, y1, -arm, -arm),
                    ] {
                        corners.moveToPoint(NSPoint::new(cx + dx, cy));
                        corners.lineToPoint(NSPoint::new(cx, cy));
                        corners.lineToPoint(NSPoint::new(cx, cy + dy));
                    }
                    corners.setLineWidth(2.5 * unit);
                    NSColor::whiteColor().setStroke();
                    corners.stroke();
                }
            }
        }

        #[unsafe(method_id(hitTest:))]
        fn hit_test(&self, _point: NSPoint) -> Option<Retained<NSView>> {
            None
        }
    }
);

struct MarksIvars {
    editor: Weak<Editor>,
}

define_class!(
    /// Annotation under the mouse and the selection frame over the image. The mouse passes through it to the canvas.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = MarksIvars]
    struct Marks;

    impl Marks {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            if let Some(editor) = self.ivars().editor.load() {
                editor.draw_marks(self.bounds().size);
            }
        }

        #[unsafe(method_id(hitTest:))]
        fn hit_test(&self, _point: NSPoint) -> Option<Retained<NSView>> {
            None
        }
    }
);

define_class!(
    /// Scroll view clip view that keeps the canvas centered inside the safe area around floating chrome.
    #[unsafe(super(NSClipView, NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    struct CenteringClipView;

    impl CenteringClipView {
        #[unsafe(method(constrainBoundsRect:))]
        fn constrain_bounds_rect(&self, proposed: NSRect) -> NSRect {
            let mut bounds: NSRect = unsafe { msg_send![super(self), constrainBoundsRect: proposed] };
            if let Some(document) = self.documentView() {
                let frame = document.frame();
                let insets = self.contentInsets();
                let visible_w = (bounds.size.width - insets.left - insets.right).max(0.0);
                let visible_h = (bounds.size.height - insets.top - insets.bottom).max(0.0);
                if frame.size.width < visible_w {
                    bounds.origin.x = (frame.size.width - visible_w) / 2.0 - insets.left;
                }
                if frame.size.height < visible_h {
                    bounds.origin.y = (frame.size.height - visible_h) / 2.0 - insets.bottom;
                }
            }
            bounds
        }
    }
);

struct ToolButtonIvars {
    hovered: Cell<bool>,
}

define_class!(
    /// Rounded icon button inside the floating Liquid Glass tool dock.
    #[unsafe(super(NSButton, objc2_app_kit::NSControl, NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ToolButtonIvars]
    struct ToolButton;

    impl ToolButton {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, dirty: NSRect) {
            let inset = NSRect::new(
                NSPoint::new(1.0, 1.0),
                NSSize::new(self.bounds().size.width - 2.0, self.bounds().size.height - 2.0),
            );
            let pill = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(inset, 8.0, 8.0);
            if self.state() == NSControlStateValueOn {
                NSColor::controlAccentColor().setFill();
                pill.fill();
            } else if self.ivars().hovered.get() {
                NSColor::labelColor().colorWithAlphaComponent(0.09).setFill();
                pill.fill();
            }
            unsafe { msg_send![super(self), drawRect: dirty] }
        }

        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, _event: &NSEvent) {
            self.ivars().hovered.set(true);
            NSView::setNeedsDisplay(self, true);
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            self.ivars().hovered.set(false);
            NSView::setNeedsDisplay(self, true);
        }
    }
);

impl ToolButton {
    fn new(
        mtm: MainThreadMarker,
        image: &NSImage,
        editor: &Editor,
        index: usize,
        tip: &str,
        active: bool,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ToolButtonIvars { hovered: Cell::new(false) });
        let button: Retained<Self> = unsafe {
            msg_send![super(this), initWithFrame: NSRect::new(NSPoint::ZERO, NSSize::new(DOCK_BUTTON, DOCK_BUTTON))]
        };
        button.setTitle(ns_string!(""));
        button.setImagePosition(NSCellImagePosition::ImageOnly);
        button.setImageScaling(NSImageScaling::ScaleNone);
        button.setImage(Some(image));
        button.setButtonType(NSButtonType::PushOnPushOff);
        button.setBordered(false);
        unsafe {
            button.setTarget(Some(editor));
            button.setAction(Some(sel!(chooseTool:)));
        }
        button.widthAnchor().constraintEqualToConstant(DOCK_BUTTON).setActive(true);
        button.heightAnchor().constraintEqualToConstant(DOCK_BUTTON).setActive(true);
        button.setTag(index as isize);
        let name = tip.split(" (").next().unwrap_or(tip);
        glass::describe(&button, name, tip);
        button.set_active(active);

        let tracking = unsafe {
            NSTrackingArea::initWithRect_options_owner_userInfo(
                NSTrackingArea::alloc(),
                NSRect::ZERO,
                NSTrackingAreaOptions::MouseEnteredAndExited
                    | NSTrackingAreaOptions::ActiveInKeyWindow
                    | NSTrackingAreaOptions::InVisibleRect,
                Some(&button),
                None,
            )
        };
        button.addTrackingArea(&tracking);
        button
    }

    fn set_active(&self, active: bool) {
        self.setState(if active { NSControlStateValueOn } else { NSControlStateValueOff });
        let tint = if active { NSColor::whiteColor() } else { NSColor::labelColor() };
        self.setContentTintColor(Some(&tint));
        NSView::setNeedsDisplay(self, true);
    }
}

/// Floating Liquid Glass tool dock grouped into selection, drawing, redaction and inspect tools.
fn dock(mtm: MainThreadMarker, editor: &Editor) -> (Retained<NSView>, Vec<Retained<ToolButton>>) {
    let buttons: Vec<_> = PALETTE
        .iter()
        .enumerate()
        .filter_map(|(index, (pointer, tip, icon, _))| {
            let image = assets::icon(icon, 15.0)?;
            Some(ToolButton::new(mtm, &image, editor, index, tip, *pointer == Pointer::Select))
        })
        .collect();
    let stack = NSStackView::new(mtm);
    stack.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
    stack.setSpacing(2.0);
    stack.setEdgeInsets(NSEdgeInsets { top: DOCK_PAD, left: DOCK_PAD, bottom: DOCK_PAD, right: DOCK_PAD });
    // Group boundaries: Select | Drawing & Text | Redact & Focus | Measure & Color.
    for (index, button) in buttons.iter().enumerate() {
        stack.addView_inGravity(button, NSStackViewGravity::Top);
        if matches!(index, 0 | 8 | 12) {
            let divider = NSBox::new(mtm);
            divider.setBoxType(NSBoxType::Custom);
            divider.setTitlePosition(NSTitlePosition::NoTitle);
            divider.setBorderWidth(0.0);
            divider.setFillColor(&NSColor::separatorColor());
            divider.widthAnchor().constraintEqualToConstant(20.0).setActive(true);
            divider.heightAnchor().constraintEqualToConstant(1.0).setActive(true);
            stack.setCustomSpacing_afterView(4.0, button);
            stack.addView_inGravity(&divider, NSStackViewGravity::Top);
            stack.setCustomSpacing_afterView(4.0, &divider);
        }
    }
    let size = stack.fittingSize();
    let frame = NSRect::new(NSPoint::new(DOCK_INSET, DOCK_INSET), NSSize::new(DOCK_WIDTH.max(size.width), size.height));
    let surface = glass::surface(mtm, frame, 18.0, true, false, &stack);
    (surface, buttons)
}

/// Floating Liquid Glass zoom pill in the bottom-right corner of the canvas.
fn zoom_pill(mtm: MainThreadMarker, editor: &Editor) -> (Retained<NSView>, Retained<NSButton>) {
    let icon_button = |svg: &[u8], action: Sel, name: &str, tip: &str| {
        let image = assets::icon(svg, 14.0).unwrap_or_default();
        let button = unsafe { NSButton::buttonWithImage_target_action(&image, Some(editor), Some(action), mtm) };
        button.setBordered(false);
        button.setContentTintColor(Some(&NSColor::labelColor()));
        button.widthAnchor().constraintEqualToConstant(26.0).setActive(true);
        button.heightAnchor().constraintEqualToConstant(26.0).setActive(true);
        glass::describe(&button, name, tip);
        button
    };
    let out_btn = icon_button(assets::ZOOM_OUT, sel!(zoomOut:), "Zoom Out", "Zoom Out (⌘−)");
    let label = unsafe {
        NSButton::buttonWithTitle_target_action(ns_string!("100%"), Some(editor), Some(sel!(zoomActual:)), mtm)
    };
    label.setBordered(false);
    label.setFont(Some(&glass::medium_tabular_font(12.0)));
    label.setContentTintColor(Some(&NSColor::labelColor()));
    label.widthAnchor().constraintEqualToConstant(46.0).setActive(true);
    label.heightAnchor().constraintEqualToConstant(26.0).setActive(true);
    glass::describe(&label, "Zoom Level", "Actual Size (⌘0)");
    let in_btn = icon_button(assets::ZOOM_IN, sel!(zoomIn:), "Zoom In", "Zoom In (⌘+)");
    let fit_btn = icon_button(assets::MAXIMIZE, sel!(zoomToFit:), "Fit to Window", "Fit to Window (⌘9)");

    let row = NSStackView::stackViewWithViews(
        &NSArray::from_retained_slice(&[view(&out_btn), view(&label), view(&in_btn), view(&fit_btn)]),
        mtm,
    );
    row.setSpacing(2.0);
    row.setEdgeInsets(NSEdgeInsets { top: 2.0, left: 6.0, bottom: 2.0, right: 6.0 });
    let size = row.fittingSize();
    let frame = NSRect::new(NSPoint::ZERO, size);
    let surface = glass::surface(mtm, frame, size.height / 2.0, true, false, &row);
    (surface, label)
}

/// Floating Liquid Glass crop action bar shown at bottom-center while Crop mode is active.
fn crop_hud(mtm: MainThreadMarker, editor: &Editor) -> CropHud {
    let info = NSTextField::labelWithString(ns_string!("Drag to crop"), mtm);
    info.setFont(Some(&glass::tabular_font(12.0)));
    info.setTextColor(Some(&NSColor::labelColor()));
    info.widthAnchor().constraintGreaterThanOrEqualToConstant(108.0).setActive(true);

    let cancel = unsafe {
        NSButton::buttonWithTitle_target_action(ns_string!("Cancel"), Some(editor), Some(sel!(cancelCrop:)), mtm)
    };
    cancel.setBezelStyle(NSBezelStyle::Push);
    cancel.setToolTip(Some(ns_string!("Cancel Crop (Esc)")));

    let apply = unsafe {
        NSButton::buttonWithTitle_target_action(ns_string!("Apply"), Some(editor), Some(sel!(applyCrop:)), mtm)
    };
    apply.setBezelStyle(NSBezelStyle::Push);
    glass::set_primary_button(&apply);
    apply.setToolTip(Some(ns_string!("Apply Crop (↵)")));
    apply.setEnabled(false);

    let row = NSStackView::stackViewWithViews(
        &NSArray::from_retained_slice(&[view(&info), view(&cancel), view(&apply)]),
        mtm,
    );
    row.setSpacing(10.0);
    row.setEdgeInsets(NSEdgeInsets { top: 6.0, left: 14.0, bottom: 6.0, right: 10.0 });
    let size = row.fittingSize();
    let frame = NSRect::new(NSPoint::ZERO, size);
    let surface = glass::surface(mtm, frame, size.height / 2.0, true, false, &row);
    surface.setAlphaValue(0.0);
    surface.setHidden(true);
    CropHud { surface, info, apply }
}

fn popup(mtm: MainThreadMarker, editor: &Editor, width: f64, titles: &[&str], action: Sel) -> Retained<NSPopUpButton> {
    let popup = NSPopUpButton::initWithFrame_pullsDown(
        NSPopUpButton::alloc(mtm),
        NSRect::new(NSPoint::ZERO, NSSize::new(width, 24.0)),
        false,
    );
    let titles: Vec<_> = titles.iter().map(|t| NSString::from_str(t)).collect();
    popup.addItemsWithTitles(&NSArray::from_retained_slice(&titles));
    unsafe {
        popup.setTarget(Some(editor));
        popup.setAction(Some(action));
    }
    popup
}

/// Opens a screenshot in the editor. Without `shot`, an image from a file or the clipboard.
pub fn open(mtm: MainThreadMarker, image: CFRetained<CGImage>, scale: f64, shot: Option<Shot>, title: &str) {
    let (width, height) = (CGImage::width(Some(&image)) as f64, CGImage::height(Some(&image)) as f64);
    let ivars = EditorIvars {
        rendered: RefCell::new(image.clone()),
        images: RefCell::new(vec![image]),
        scale,
        shot,
        history: RefCell::new(History::new(Doc {
            state: State::original(width, height),
            annotations: Vec::new(),
            base: 0,
            backdrop: None,
        })),
        pointer: Cell::new(Pointer::Select),
        color: Cell::new(Color::RED),
        size: Cell::new(Size::Medium),
        styles: Cell::new([0; Tool::ALL.len()]),
        pick_format: Cell::new(0),
        hover: Cell::new(None),
        layout: Cell::new(Layout { width, height, card: (0.0, 0.0, width, height), content: (0.0, 0.0) }),
        last_backdrop: Cell::new(Backdrop::default()),
        backdrop_popover: OnceCell::new(),
        backdrop_controls: OnceCell::new(),
        selected: Cell::new(None),
        drag: RefCell::new(None),
        hidden: Cell::new(None),
        window: OnceCell::new(),
        scroll: OnceCell::new(),
        canvas: OnceCell::new(),
        image_view: OnceCell::new(),
        marks: OnceCell::new(),
        dock: OnceCell::new(),
        palette: OnceCell::new(),
        zoom_pill: OnceCell::new(),
        zoom_label: OnceCell::new(),
        crop_hud: OnceCell::new(),
        color_well: OnceCell::new(),
        size_popup: OnceCell::new(),
        style_popup: OnceCell::new(),
        size_fields: RefCell::new(None),
    };
    let editor: Retained<Editor> = unsafe { msg_send![super(Editor::alloc(mtm).set_ivars(ivars)), init] };
    let settings = Settings::load();

    let screen = NSScreen::mainScreen(mtm);
    let backing = screen.as_ref().map_or(2.0, |s| s.backingScaleFactor());
    let visible = screen.as_ref().map_or(NSRect::new(NSPoint::ZERO, NSSize::new(1440.0, 900.0)), |s| s.visibleFrame());
    let natural = NSSize::new(width / backing, height / backing);
    let content = NSSize::new(
        (natural.width + DOCK_CLEARANCE + 32.0).min(visible.size.width * MAX_SCREEN_SHARE).max(MIN_WINDOW.width),
        (natural.height + 110.0).min(visible.size.height * MAX_SCREEN_SHARE).max(MIN_WINDOW.height),
    );

    let window: Retained<NSWindow> = unsafe {
        msg_send![
            NSWindow::alloc(mtm),
            initWithContentRect: NSRect::new(NSPoint::ZERO, content),
            styleMask: NSWindowStyleMask::Titled
                | NSWindowStyleMask::Closable
                | NSWindowStyleMask::Miniaturizable
                | NSWindowStyleMask::Resizable
                | NSWindowStyleMask::FullSizeContentView,
            backing: NSBackingStoreType::Buffered,
            defer: false,
        ]
    };
    // The window holds EDITORS through the editor, otherwise close() would free it a second time.
    unsafe { window.setReleasedWhenClosed(false) };
    window.setTitle(&NSString::from_str(title));
    window.setContentMinSize(MIN_WINDOW);
    window.setLevel(if settings.editor_on_top { NSFloatingWindowLevel } else { NSNormalWindowLevel });
    window.setDelegate(Some(ProtocolObject::from_ref(&*editor)));

    // The toolbar delegate needs the style controls, so they are created before it.
    let color_well =
        NSColorWell::initWithFrame(NSColorWell::alloc(mtm), NSRect::new(NSPoint::ZERO, NSSize::new(34.0, 24.0)));
    color_well.setColorWellStyle(NSColorWellStyle::Minimal);
    color_well.widthAnchor().constraintEqualToConstant(34.0).setActive(true);
    color_well.heightAnchor().constraintEqualToConstant(24.0).setActive(true);
    glass::describe(&color_well, "Color", "Annotation Color");
    unsafe {
        color_well.setTarget(Some(&*editor));
        color_well.setAction(Some(sel!(colorChanged:)));
    }
    let _ = editor.ivars().color_well.set(color_well);
    let sizes: Vec<_> = Size::ALL.iter().map(|s| s.title()).collect();
    let size_popup = popup(mtm, &editor, 56.0, &sizes, sel!(sizeChanged:));
    glass::describe(&size_popup, "Size", "Annotation Size");
    let _ = editor.ivars().size_popup.set(size_popup);
    let style_popup = popup(mtm, &editor, 118.0, &[], sel!(styleChanged:));
    glass::describe(&style_popup, "Style", "Tool Style");
    let _ = editor.ivars().style_popup.set(style_popup);
    editor.sync_controls();

    let toolbar = NSToolbar::initWithIdentifier(NSToolbar::alloc(mtm), ns_string!("KadroEditor"));
    toolbar.setDisplayMode(NSToolbarDisplayMode::IconOnly);
    toolbar.setDelegate(Some(ProtocolObject::from_ref(&*editor)));
    window.setToolbar(Some(&toolbar));
    window.setToolbarStyle(NSWindowToolbarStyle::Unified);

    // Canvas fills the whole window so it glides smoothly beneath the Liquid Glass toolbar and floating chrome.
    let root = NSView::initWithFrame(NSView::alloc(mtm), NSRect::new(NSPoint::ZERO, content));
    let scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), NSRect::new(NSPoint::ZERO, content));
    let clip: Retained<CenteringClipView> =
        unsafe { msg_send![CenteringClipView::alloc(mtm), initWithFrame: NSRect::ZERO] };
    scroll.setContentView(&clip);
    scroll.setHasVerticalScroller(true);
    scroll.setHasHorizontalScroller(true);
    scroll.setAllowsMagnification(true);
    scroll.setMinMagnification(MIN_ZOOM);
    scroll.setMaxMagnification(MAX_ZOOM);
    scroll.setAutomaticallyAdjustsContentInsets(false);
    scroll.setBackgroundColor(&NSColor::underPageBackgroundColor());
    scroll.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );

    let canvas_ivars = CanvasIvars {
        editor: Weak::from_retained(&editor),
        overlay: OnceCell::new(),
        cropping: Cell::new(false),
        start: Cell::new(None),
        selection: Cell::new(None),
    };
    let canvas: Retained<Canvas> = unsafe {
        msg_send![super(Canvas::alloc(mtm).set_ivars(canvas_ivars)), initWithFrame: NSRect::new(NSPoint::ZERO, natural)]
    };
    let tracking = unsafe {
        NSTrackingArea::initWithRect_options_owner_userInfo(
            NSTrackingArea::alloc(),
            NSRect::ZERO,
            NSTrackingAreaOptions::MouseMoved
                | NSTrackingAreaOptions::MouseEnteredAndExited
                | NSTrackingAreaOptions::ActiveInKeyWindow
                | NSTrackingAreaOptions::InVisibleRect,
            Some(&canvas),
            None,
        )
    };
    canvas.addTrackingArea(&tracking);
    let sizable = NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable;
    let image_view = NSImageView::initWithFrame(NSImageView::alloc(mtm), NSRect::new(NSPoint::ZERO, natural));
    image_view.setImageScaling(NSImageScaling::ScaleAxesIndependently);
    image_view.setAutoresizingMask(sizable);
    canvas.addSubview(&image_view);
    let marks: Retained<Marks> = unsafe {
        msg_send![
            super(Marks::alloc(mtm).set_ivars(MarksIvars { editor: Weak::from_retained(&editor) })),
            initWithFrame: NSRect::new(NSPoint::ZERO, natural)
        ]
    };
    marks.setAutoresizingMask(sizable);
    canvas.addSubview(&marks);
    let overlay: Retained<CropOverlay> = unsafe {
        msg_send![
            super(CropOverlay::alloc(mtm).set_ivars(OverlayIvars { canvas: Weak::from_retained(&canvas) })),
            initWithFrame: NSRect::new(NSPoint::ZERO, natural)
        ]
    };
    overlay.setAutoresizingMask(sizable);
    canvas.addSubview(&overlay);
    let _ = canvas.ivars().overlay.set(overlay);
    scroll.setDocumentView(Some(&canvas));
    root.addSubview(&scroll);

    // Floating Liquid Glass controls live on a separate layer above the canvas.
    let (dock_view, palette_buttons) = dock(mtm, &editor);
    root.addSubview(&dock_view);
    let (zoom_view, zoom_label) = zoom_pill(mtm, &editor);
    root.addSubview(&zoom_view);
    let hud = crop_hud(mtm, &editor);
    root.addSubview(&hud.surface);

    window.setContentView(Some(&root));
    window.makeFirstResponder(Some(&canvas));

    // SAFETY: `editor` removes itself as observer in `windowWillClose:` before deallocation.
    unsafe {
        NSNotificationCenter::defaultCenter().addObserver_selector_name_object(
            &editor,
            sel!(magnificationEnded:),
            Some(NSScrollViewDidEndLiveMagnifyNotification),
            Some(&scroll),
        );
    }

    let _ = editor.ivars().window.set(window.clone());
    let _ = editor.ivars().scroll.set(scroll);
    let _ = editor.ivars().canvas.set(canvas);
    let _ = editor.ivars().image_view.set(image_view);
    let _ = editor.ivars().marks.set(marks);
    let _ = editor.ivars().dock.set(dock_view);
    let _ = editor.ivars().palette.set(palette_buttons);
    let _ = editor.ivars().zoom_pill.set(zoom_view);
    let _ = editor.ivars().zoom_label.set(zoom_label);
    let _ = editor.ivars().crop_hud.set(hud);
    editor.layout_chrome();
    editor.refresh(false);
    window.center();
    NSApplication::sharedApplication(mtm).activate();
    window.makeKeyAndOrderFront(None);
    editor.layout_chrome();
    editor.initial_zoom();
    EDITORS.with_borrow_mut(|editors| editors.push(editor));
}

/// Places a screenshot on the canvas of the editor that was waiting for it. If that editor was closed, the screenshot is dropped.
pub fn place_capture(image: CFRetained<CGImage>, scale: f64) {
    if let Some(editor) = ADD_TARGET.take().and_then(|weak| weak.load()) {
        editor.place(image, scale);
    }
}

/// Opens the last screenshot in the editor. If there are no screenshots yet, only beeps.
pub fn open_last(mtm: MainThreadMarker) {
    match pin::load_last() {
        Some((image, scale)) => open(mtm, image, scale, pin::last_shot(), "Screenshot"),
        None => NSBeep(),
    }
}

/// Opens an image from a file.
pub fn open_file(mtm: MainThreadMarker, path: &Path) {
    let decoded = read_image_file(path).ok().and_then(|bytes| output::decode(&bytes));
    let Some((image, scale)) = decoded else {
        let alert = NSAlert::new(mtm);
        alert.setMessageText(ns_string!("Couldn't open the image"));
        alert.setInformativeText(&NSString::from_str(&path.display().to_string()));
        alert.runModal();
        return;
    };
    let title = path.file_stem().map_or_else(|| "Image".into(), |s| s.to_string_lossy().into_owned());
    open(mtm, image, scale, None, &title);
}

/// Largest image file the editor reads.
const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// Bytes of a regular file up to [`MAX_FILE_BYTES`]. Paths come from links too, and reading
/// a FIFO or `/dev/zero` would never finish.
fn read_image_file(path: &Path) -> std::io::Result<Vec<u8>> {
    let metadata = std::fs::metadata(path)?;
    if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
        return Err(std::io::Error::other("not an image file"));
    }
    std::fs::read(path)
}

/// Asks to pick an image and opens it.
pub fn choose_file(mtm: MainThreadMarker) {
    let panel = NSOpenPanel::openPanel(mtm);
    if let Some(images) = UTType::typeWithIdentifier(ns_string!("public.image")) {
        panel.setAllowedContentTypes(&NSArray::from_retained_slice(&[images]));
    }
    NSApplication::sharedApplication(mtm).activate();
    if panel.runModal() == NSModalResponseOK
        && let Some(path) = panel.URL().and_then(|url| url.path())
    {
        open_file(mtm, Path::new(&path.to_string()));
    }
}

/// Opens an image from the clipboard. If there is no image, only beeps.
pub fn open_clipboard(mtm: MainThreadMarker) {
    let pasteboard = NSPasteboard::generalPasteboard();
    // SAFETY: the system pasteboard type constants live for the whole process.
    let types = unsafe { [NSPasteboardTypePNG, NSPasteboardTypeTIFF] };
    let decoded =
        types.iter().find_map(|kind| pasteboard.dataForType(kind)).and_then(|data| output::decode(&data.to_vec()));
    match decoded {
        Some((image, scale)) => open(mtm, image, scale, None, "Clipboard"),
        None => NSBeep(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_regular_files_are_read() {
        let dir = std::env::temp_dir().join(format!("kadro-open-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("shot.png");
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let file = dir.join("real.png");
        std::fs::write(&file, b"png").unwrap();

        assert!(read_image_file(&fifo).is_err());
        assert!(read_image_file(Path::new("/dev/zero")).is_err());
        assert!(read_image_file(&dir).is_err());
        assert_eq!(read_image_file(&file).unwrap(), b"png");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
