//! Library window: search and screenshots as tiles in three sizes or as a list.
//!
//! The grid draws only visible cells, and thumbnails are prepared in the background and cached on disk,
//! so thousands of screenshots open instantly. A closed window holds nothing in memory.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSApplication, NSAutoresizingMaskOptions, NSBackingStoreType, NSBezierPath,
    NSButton, NSColor, NSCompositingOperation, NSEvent, NSEventModifierFlags, NSFont, NSFontAttributeName,
    NSFontWeightMedium, NSForegroundColorAttributeName, NSGraphicsContext, NSImage, NSImageView, NSLayoutAttribute,
    NSLineBreakMode, NSMenu, NSMenuItem, NSMutableParagraphStyle, NSParagraphStyleAttributeName, NSResponder,
    NSScrollView, NSSearchField, NSSearchToolbarItem, NSSegmentSwitchTracking, NSSegmentedControl, NSStackView,
    NSStringDrawingOptions, NSStringNSExtendedStringDrawing, NSTextAlignment, NSTextField, NSToolbar,
    NSToolbarDelegate, NSToolbarDisplayMode, NSToolbarFlexibleSpaceItemIdentifier, NSToolbarItem,
    NSToolbarItemValidation, NSToolbarSpaceItemIdentifier, NSTrackingArea, NSTrackingAreaOptions,
    NSUserInterfaceLayoutOrientation, NSView, NSWindow, NSWindowDelegate, NSWindowStyleMask, NSWindowToolbarStyle,
    NSWorkspace,
};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_graphics::CGImage;
use objc2_foundation::{
    NSArray, NSCopying, NSDate, NSDateFormatter, NSDictionary, NSFileManager, NSNotification, NSObject,
    NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, NSTimer, NSURL, ns_string,
};
use objc2_image_io::{
    CGImageSource, kCGImageSourceCreateThumbnailFromImageAlways, kCGImageSourceCreateThumbnailWithTransform,
    kCGImageSourceThumbnailMaxPixelSize,
};

use crate::library::{self, Entry};
use crate::settings::{self, Settings};
use crate::{assets, editor, glass, keys, output, preview, sigv4, upload};

/// Thumbnails are at most this many pixels on the long side.
const THUMBNAIL_PIXELS: f64 = 520.0;
/// How many thumbnails to keep in memory. The earliest loaded are evicted first.
const CACHED_THUMBNAILS: usize = 240;
const SPACING: f64 = 12.0;
const CAPTION: f64 = 38.0;
const LIST_ROW: f64 = 56.0;

unsafe extern "C" {
    fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
}

thread_local! {
    static BROWSER: RefCell<Option<Retained<Browser>>> = const { RefCell::new(None) };
    // The closed window lives until the end of the close handler, it must not be freed in the middle of it.
    static RETIRED: RefCell<Option<Retained<Browser>>> = const { RefCell::new(None) };
}

/// Screenshot view mode.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum View {
    Small,
    Medium,
    Large,
    List,
}

impl View {
    const ALL: [View; 4] = [View::Small, View::Medium, View::Large, View::List];

    fn tile(self) -> f64 {
        match self {
            View::Small => 120.0,
            View::Medium => 180.0,
            View::Large => 260.0,
            View::List => 0.0,
        }
    }
}

/// Number of columns and cell size for a given `width`.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Grid {
    pub columns: usize,
    pub cell: NSSize,
}

pub fn grid(view: View, width: f64) -> Grid {
    if view == View::List {
        return Grid { columns: 1, cell: NSSize::new(width, LIST_ROW) };
    }
    let tile = view.tile();
    let columns = (((width - SPACING) / (tile + SPACING)).floor() as usize).max(1);
    // Extra width is shared between columns so the row reaches the right edge.
    let cell_width = (width - SPACING) / columns as f64 - SPACING;
    Grid { columns, cell: NSSize::new(cell_width, cell_width * 0.66 + CAPTION) }
}

impl Grid {
    /// Height of the grid for `count` screenshots.
    pub fn height(self, count: usize) -> f64 {
        let rows = count.div_ceil(self.columns);
        rows as f64 * (self.cell.height + SPACING) + SPACING
    }

    /// Cell of screenshot `index`, origin at the top left.
    pub fn rect(self, index: usize) -> NSRect {
        let (row, column) = (index / self.columns, index % self.columns);
        NSRect::new(
            NSPoint::new(
                SPACING + column as f64 * (self.cell.width + SPACING),
                SPACING + row as f64 * (self.cell.height + SPACING),
            ),
            self.cell,
        )
    }

    /// Screenshot under the point, if it hit a cell rather than a gap.
    pub fn index_at(self, point: NSPoint, count: usize) -> Option<usize> {
        let column = ((point.x - SPACING) / (self.cell.width + SPACING)).floor();
        let row = ((point.y - SPACING) / (self.cell.height + SPACING)).floor();
        if column < 0.0 || row < 0.0 || column as usize >= self.columns {
            return None;
        }
        let index = row as usize * self.columns + column as usize;
        let rect = self.rect(index);
        let inside = point.x <= rect.origin.x + rect.size.width && point.y <= rect.origin.y + rect.size.height;
        (inside && index < count).then_some(index)
    }

    /// Screenshots whose cells intersect the vertical band.
    pub fn visible(self, top: f64, bottom: f64, count: usize) -> std::ops::Range<usize> {
        let row_height = self.cell.height + SPACING;
        let first = ((top - SPACING) / row_height).floor().max(0.0) as usize;
        let last = ((bottom - SPACING) / row_height).ceil().max(0.0) as usize;
        (first * self.columns).min(count)..((last + 1) * self.columns).min(count)
    }
}

/// Screenshot in the window: the index record and its date for display and search.
struct Item {
    entry: Entry,
    date: String,
    time: String,
}

/// Empty-state overlay shown when the library has no items or a search yields zero matches.
struct EmptyState {
    container: Retained<NSStackView>,
    icon: Retained<NSImageView>,
    title: Retained<NSTextField>,
    subtitle: Retained<NSTextField>,
    clear_button: Retained<NSButton>,
}

struct BrowserIvars {
    items: RefCell<Vec<Item>>,
    /// Indexes into `items` of the screenshots shown after search.
    shown: RefCell<Vec<usize>>,
    view: Cell<View>,
    selected: Cell<Option<usize>>,
    hovered: Cell<Option<usize>>,
    thumbnails: RefCell<HashMap<PathBuf, Retained<NSImage>>>,
    /// Thumbnail load order, used to evict the oldest.
    loaded: RefCell<VecDeque<PathBuf>>,
    loading: RefCell<HashSet<PathBuf>>,
    window: OnceCell<Retained<NSWindow>>,
    scroll: OnceCell<Retained<NSScrollView>>,
    tiles: OnceCell<Retained<Tiles>>,
    search: OnceCell<Retained<NSSearchField>>,
    segments: OnceCell<Retained<NSSegmentedControl>>,
    empty: OnceCell<EmptyState>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = BrowserIvars]
    struct Browser;

    impl Browser {
        #[unsafe(method(searchChanged:))]
        fn search_changed(&self, _sender: Option<&AnyObject>) {
            self.reload();
        }

        #[unsafe(method(clearSearch:))]
        fn clear_search(&self, _sender: Option<&AnyObject>) {
            if let Some(search) = self.ivars().search.get() {
                search.setStringValue(ns_string!(""));
            }
            self.reload();
            if let Some(window) = self.ivars().window.get() {
                window.makeFirstResponder(Some(self.tiles()));
            }
        }

        #[unsafe(method(viewChanged:))]
        fn view_changed(&self, sender: &NSSegmentedControl) {
            let view = View::ALL.get(sender.selectedSegment().max(0) as usize).copied().unwrap_or(View::Medium);
            self.ivars().view.set(view);
            settings::set_string(VIEW_KEY, &sender.selectedSegment().to_string());
            self.relayout();
        }

        #[unsafe(method(openSelected:))]
        fn open_selected(&self, _sender: Option<&AnyObject>) {
            if let Some(path) = self.selected_path() {
                editor::open_file(self.mtm(), &path);
            }
        }

        #[unsafe(method(copySelected:))]
        fn copy_selected(&self, _sender: Option<&AnyObject>) {
            if let Some((image, scale)) = self.selected_image() {
                output::copy_in_background(image, scale);
                if let Some(screen) = self.ivars().window.get().and_then(|w| w.screen()) {
                    preview::popup_on(self.mtm(), "Copied to clipboard", &screen);
                }
            }
        }

        #[unsafe(method(revealSelected:))]
        fn reveal_selected(&self, _sender: Option<&AnyObject>) {
            if let Some(path) = self.selected_path() {
                let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
                NSWorkspace::sharedWorkspace().activateFileViewerSelectingURLs(&NSArray::from_retained_slice(&[url]));
            }
        }

        #[unsafe(method(uploadSelected:))]
        fn upload_selected(&self, _sender: Option<&AnyObject>) {
            if let Some((image, scale)) = self.selected_image() {
                upload::upload(self.mtm(), image, scale, None);
            }
        }

        #[unsafe(method(trashSelected:))]
        fn trash_selected(&self, _sender: Option<&AnyObject>) {
            self.trash();
        }
    }

    unsafe impl NSObjectProtocol for Browser {}

    unsafe impl NSToolbarDelegate for Browser {
        #[unsafe(method_id(toolbar:itemForItemIdentifier:willBeInsertedIntoToolbar:))]
        fn toolbar_item(&self, _toolbar: &NSToolbar, identifier: &NSString, _inserted: bool) -> Option<Retained<NSToolbarItem>> {
            self.toolbar_item_for(identifier)
        }

        #[unsafe(method_id(toolbarDefaultItemIdentifiers:))]
        fn default_items(&self, _toolbar: &NSToolbar) -> Retained<NSArray<NSString>> {
            library_toolbar_identifiers()
        }

        #[unsafe(method_id(toolbarAllowedItemIdentifiers:))]
        fn allowed_items(&self, _toolbar: &NSToolbar) -> Retained<NSArray<NSString>> {
            library_toolbar_identifiers()
        }
    }

    unsafe impl NSToolbarItemValidation for Browser {
        #[unsafe(method(validateToolbarItem:))]
        fn validate_toolbar_item(&self, item: &NSToolbarItem) -> bool {
            match item.itemIdentifier().to_string().as_str() {
                "open" | "copy" | "reveal" | "upload" | "trash" => self.ivars().selected.get().is_some(),
                _ => true,
            }
        }
    }

    unsafe impl NSWindowDelegate for Browser {
        #[unsafe(method(windowDidResize:))]
        fn window_did_resize(&self, _notification: &NSNotification) {
            self.relayout();
        }

        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            if let Some(browser) = BROWSER.take() {
                RETIRED.set(Some(browser));
                DispatchQueue::main().exec_async(|| drop(RETIRED.take()));
                // Thumbnails are freed, but malloc keeps their memory in reserve. A second later
                // Core Animation releases its copies, and the free memory goes back to the system.
                let relieve = RcBlock::new(|_timer: NonNull<NSTimer>| {
                    // SAFETY: null means all malloc zones, the function returns only free memory to the system.
                    unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) };
                });
                unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(1.0, false, &relieve) };
            }
        }
    }
);

/// Preferences key for the screenshot view mode.
const VIEW_KEY: &str = "libraryView";

fn library_toolbar_identifiers() -> Retained<NSArray<NSString>> {
    // SAFETY: system constants are immutable strings that live for the whole process.
    let (space, flexible) = unsafe { (NSToolbarSpaceItemIdentifier, NSToolbarFlexibleSpaceItemIdentifier) };
    let mut ids = vec![
        NSString::from_str("view"),
        space.copy(),
        NSString::from_str("open"),
        NSString::from_str("copy"),
        NSString::from_str("reveal"),
    ];
    if settings::upload_enabled() {
        ids.push(NSString::from_str("upload"));
    }
    ids.push(NSString::from_str("trash"));
    ids.push(flexible.copy());
    ids.push(NSString::from_str("search"));
    NSArray::from_retained_slice(&ids)
}

impl Browser {
    fn toolbar_item_for(&self, identifier: &NSString) -> Option<Retained<NSToolbarItem>> {
        let mtm = self.mtm();
        let id = identifier.to_string();
        if id == "search" {
            let item = NSSearchToolbarItem::initWithItemIdentifier(NSSearchToolbarItem::alloc(mtm), identifier);
            item.setPreferredWidthForSearchField(250.0);
            let field = item.searchField();
            field.setPlaceholderString(Some(ns_string!("Search names, dates and text")));
            field.setSendsSearchStringImmediately(true);
            unsafe {
                field.setTarget(Some(self));
                field.setAction(Some(sel!(searchChanged:)));
            }
            let _ = self.ivars().search.set(field);
            return Some(item.into_super());
        }
        let item = NSToolbarItem::initWithItemIdentifier(NSToolbarItem::alloc(mtm), identifier);
        if id == "view" {
            let segments = self.ivars().segments.get()?;
            item.setLabel(ns_string!("View"));
            item.setToolTip(Some(ns_string!("Thumbnail Size")));
            item.setView(Some(segments));
            return Some(item);
        }
        let (label, tip, icon, action) = match id.as_str() {
            "open" => ("Open in Editor", "Open in Editor (↵)", assets::SQUARE_PEN, objc2::sel!(openSelected:)),
            "copy" => ("Copy", "Copy (⌘C)", assets::COPY, objc2::sel!(copySelected:)),
            "reveal" => ("Show in Finder", "Show in Finder", assets::FOLDER_OPEN, objc2::sel!(revealSelected:)),
            "upload" => ("Upload", "Upload", assets::CLOUD_UPLOAD, objc2::sel!(uploadSelected:)),
            "trash" => ("Move to Trash", "Move to Trash (⌘⌫)", assets::X, objc2::sel!(trashSelected:)),
            _ => return None,
        };
        item.setLabel(&NSString::from_str(label));
        item.setToolTip(Some(&NSString::from_str(tip)));
        item.setImage(assets::icon(icon, 16.0).as_deref());
        unsafe {
            item.setTarget(Some(self));
            item.setAction(Some(action));
        }
        Some(item)
    }

    fn tiles(&self) -> &Tiles {
        self.ivars().tiles.get().expect("built with the window")
    }

    fn validate_toolbar(&self) {
        if let Some(toolbar) = self.ivars().window.get().and_then(|w| w.toolbar()) {
            toolbar.validateVisibleItems();
        }
    }

    fn set_selected(&self, index: Option<usize>) {
        self.ivars().selected.set(index);
        self.tiles().setNeedsDisplay(true);
        self.validate_toolbar();
    }

    /// Rereads the index and applies the search.
    fn reload(&self) {
        let date_formatter = NSDateFormatter::new();
        date_formatter.setDateFormat(Some(ns_string!("yyyy-MM-dd")));
        let time_formatter = NSDateFormatter::new();
        time_formatter.setDateFormat(Some(ns_string!("HH:mm")));
        let items: Vec<Item> = library::entries()
            .into_iter()
            .map(|entry| {
                let date = NSDate::dateWithTimeIntervalSince1970(entry.modified as f64);
                Item {
                    date: date_formatter.stringFromDate(&date).to_string(),
                    time: time_formatter.stringFromDate(&date).to_string(),
                    entry,
                }
            })
            .collect();
        let query = self.ivars().search.get().map(|s| s.stringValue().to_string()).unwrap_or_default();
        let shown: Vec<usize> = items
            .iter()
            .enumerate()
            .filter(|(_, item)| item.entry.matches(&query, &item.date))
            .map(|(i, _)| i)
            .collect();
        if let Some(window) = self.ivars().window.get() {
            let text = match (shown.len(), items.len()) {
                (0, 0) => String::new(),
                (1, 1) => "1 screenshot".to_string(),
                (shown, total) if shown == total => format!("{total} screenshots"),
                (shown, total) => format!("{shown} of {total}"),
            };
            window.setSubtitle(&NSString::from_str(&text));
        }
        let total = items.len();
        let visible_count = shown.len();
        *self.ivars().items.borrow_mut() = items;
        *self.ivars().shown.borrow_mut() = shown;
        self.ivars().selected.set(None);
        self.ivars().hovered.set(None);
        self.update_empty_state(total, visible_count, &query);
        self.validate_toolbar();
        self.relayout();
    }

    fn update_empty_state(&self, total: usize, visible: usize, query: &str) {
        let Some(empty) = self.ivars().empty.get() else { return };
        if visible > 0 {
            empty.container.setHidden(true);
            return;
        }
        let searching = total > 0 && !query.trim().is_empty();
        let icon_svg = if searching { assets::MAGNIFIER } else { assets::LIBRARY };
        empty.icon.setImage(assets::icon(icon_svg, 36.0).as_deref());
        if searching {
            empty.title.setStringValue(ns_string!("No matching screenshots"));
            empty.subtitle.setStringValue(ns_string!("Try a different name, date or word from the screenshot."));
        } else {
            empty.title.setStringValue(ns_string!("No screenshots yet"));
            empty.subtitle.setStringValue(ns_string!("Saved screenshots appear here automatically."));
        }
        empty.clear_button.setHidden(!searching);
        empty.container.setHidden(false);
    }

    /// Fits the grid height to the window width and the number of screenshots.
    fn relayout(&self) {
        let Some(scroll) = self.ivars().scroll.get() else { return };
        let width = scroll.contentSize().width;
        let layout = grid(self.ivars().view.get(), width);
        let height = layout.height(self.ivars().shown.borrow().len()).max(scroll.contentSize().height);
        self.tiles().setFrameSize(NSSize::new(width, height));
        self.tiles().setNeedsDisplay(true);
    }

    fn selected_path(&self) -> Option<PathBuf> {
        self.selected_entry().map(|entry| entry.path)
    }

    fn selected_entry(&self) -> Option<library::Entry> {
        let index = self.ivars().selected.get()?;
        let item = *self.ivars().shown.borrow().get(index)?;
        self.ivars().items.borrow().get(item).map(|i| i.entry.clone())
    }

    fn selected_image(&self) -> Option<(CFRetained<CGImage>, f64)> {
        std::fs::read(self.selected_path()?).ok().and_then(|bytes| output::decode(&bytes))
    }

    /// Moves the selected screenshot to the Trash. It can be restored from there, so there is no prompt.
    fn trash(&self) {
        let Some(library::Entry { path, modified, .. }) = self.selected_entry() else { return };
        let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
        match NSFileManager::defaultManager().trashItemAtURL_resultingItemURL_error(&url, None) {
            Ok(()) => {
                library::forget(&path);
                let _ = std::fs::remove_file(thumbnail_cache(&path, modified));
                self.reload();
            }
            Err(err) => {
                let alert = NSAlert::new(self.mtm());
                alert.setMessageText(ns_string!("Couldn't move the screenshot to the Trash"));
                alert.setInformativeText(&err.localizedDescription());
                alert.runModal();
            }
        }
    }

    /// Thumbnail from the memory cache. If missing, starts preparing it in the background and returns None.
    fn thumbnail(&self, path: &Path, modified: u64) -> Option<Retained<NSImage>> {
        if let Some(image) = self.ivars().thumbnails.borrow().get(path) {
            return Some(image.clone());
        }
        if !self.ivars().loading.borrow_mut().insert(path.to_path_buf()) {
            return None;
        }
        let path = path.to_path_buf();
        let weak = Weak::from_retained(&BROWSER.with_borrow(Clone::clone)?);
        let weak = Sendable(weak);
        output::in_background(move || {
            let image = cached_thumbnail(&path, modified).map(Sendable);
            DispatchQueue::main().exec_async(move || {
                let Some(browser) = weak.into_inner().load() else { return };
                browser.ivars().loading.borrow_mut().remove(&path);
                let Some(image) = image else { return };
                let image = image.into_inner();
                let size = NSSize::new(CGImage::width(Some(&image)) as f64, CGImage::height(Some(&image)) as f64);
                let ns_image = NSImage::initWithCGImage_size(NSImage::alloc(), &image, size);
                let mut loaded = browser.ivars().loaded.borrow_mut();
                let mut thumbnails = browser.ivars().thumbnails.borrow_mut();
                while loaded.len() >= CACHED_THUMBNAILS {
                    if let Some(oldest) = loaded.pop_front() {
                        thumbnails.remove(&oldest);
                    }
                }
                loaded.push_back(path.clone());
                thumbnails.insert(path, ns_image);
                drop((loaded, thumbnails));
                browser.tiles().setNeedsDisplay(true);
            });
        });
        None
    }
}

/// Wrapper to pass an object to the main thread, where it is used.
struct Sendable<T>(T);
// SAFETY: the value is only moved between threads and is used on the main thread or in the background without shared access.
unsafe impl<T> Send for Sendable<T> {}

impl<T> Sendable<T> {
    /// A method rather than field destructuring: the closure captures the whole wrapper, not its non-Send field.
    fn into_inner(self) -> T {
        self.0
    }
}

fn thumbnails_directory() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    home.join("Library/Caches/Kadro/Thumbnails")
}

/// Thumbnail file in the cache for this path and modification time.
fn thumbnail_cache(path: &Path, modified: u64) -> PathBuf {
    let key = sigv4::hex(&sigv4::sha256(format!("{}|{modified}", path.display()).as_bytes()));
    thumbnails_directory().join(format!("{}.jpg", &key[..24]))
}

/// Thumbnail from disk, or a new one that goes straight into the cache. The cache name depends on the path
/// and modification time, so a changed file gets a new thumbnail.
fn cached_thumbnail(path: &Path, modified: u64) -> Option<CFRetained<CGImage>> {
    let cache = thumbnail_cache(path, modified);
    if let Some((image, _)) = std::fs::read(&cache).ok().and_then(|bytes| output::decode(&bytes)) {
        return Some(image);
    }
    let bytes = std::fs::read(path).ok()?;
    let source = unsafe { CGImageSource::with_data(&objc2_core_foundation::CFData::from_bytes(&bytes), None) }?;
    let size = CFNumber::new_f64(THUMBNAIL_PIXELS);
    let yes = CFBoolean::new(true);
    // SAFETY: the keys are ImageIO constants, they live for the whole process.
    let keys = unsafe {
        [
            kCGImageSourceCreateThumbnailFromImageAlways,
            kCGImageSourceCreateThumbnailWithTransform,
            kCGImageSourceThumbnailMaxPixelSize,
        ]
    };
    let values: [&CFType; 3] = [yes.as_ref(), yes.as_ref(), size.as_ref()];
    let options = CFDictionary::<CFString, CFType>::from_slices(&keys, &values);
    let thumbnail = unsafe { source.thumbnail_at_index(0, Some(options.as_opaque())) }?;
    let written = std::fs::create_dir_all(thumbnails_directory())
        .and_then(|()| output::write_to(&cache.with_extension("jpg"), &thumbnail, 1.0));
    if let Err(err) = written {
        eprintln!("kadro: failed to cache a thumbnail: {err}");
    }
    Some(thumbnail)
}

struct TilesIvars {
    browser: Weak<Browser>,
}

define_class!(
    /// Screenshot grid. Draws only visible cells.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = TilesIvars]
    struct Tiles;

    impl Tiles {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, dirty: NSRect) {
            if let Some(browser) = self.ivars().browser.load() {
                draw(&browser, self.bounds().size.width, dirty);
            }
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let Some(browser) = self.ivars().browser.load() else { return };
            if let Some(window) = self.window() {
                window.makeFirstResponder(Some(self));
            }
            self.select_at(&browser, event);
            if event.clickCount() >= 2 {
                unsafe { msg_send![&*browser, openSelected: std::ptr::null::<AnyObject>()] }
            }
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            let Some(browser) = self.ivars().browser.load() else { return };
            let point = self.convertPoint_fromView(event.locationInWindow(), None);
            let count = browser.ivars().shown.borrow().len();
            let hovered = grid(browser.ivars().view.get(), self.bounds().size.width).index_at(point, count);
            if browser.ivars().hovered.replace(hovered) != hovered {
                self.setNeedsDisplay(true);
            }
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            let Some(browser) = self.ivars().browser.load() else { return };
            if browser.ivars().hovered.replace(None).is_some() {
                self.setNeedsDisplay(true);
            }
        }

        #[unsafe(method_id(menuForEvent:))]
        fn menu_for_event(&self, event: &NSEvent) -> Option<Retained<NSMenu>> {
            self.menu_at(event)
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            let Some(browser) = self.ivars().browser.load() else { return };
            let command = event.modifierFlags().contains(NSEventModifierFlags::Command);
            match event.keyCode() {
                keys::RETURN | keys::ENTER | keys::SPACE => {
                    unsafe { msg_send![&*browser, openSelected: std::ptr::null::<AnyObject>()] }
                }
                keys::DELETE if command => browser.trash(),
                keys::C if command => unsafe { msg_send![&*browser, copySelected: std::ptr::null::<AnyObject>()] },
                keys::F if command => {
                    if let (Some(window), Some(search)) = (self.window(), browser.ivars().search.get()) {
                        window.makeFirstResponder(Some(search));
                    }
                }
                keys::W if command => {
                    if let Some(window) = self.window() {
                        window.close();
                    }
                }
                keys::ESCAPE => {
                    if browser.ivars().selected.get().is_some() {
                        browser.set_selected(None);
                    } else if browser.ivars().search.get().is_some_and(|s| !s.stringValue().is_empty()) {
                        unsafe { msg_send![&*browser, clearSearch: std::ptr::null::<AnyObject>()] }
                    }
                }
                keys::LEFT | keys::RIGHT | keys::UP | keys::DOWN => {
                    self.move_selection(&browser, event.keyCode());
                }
                _ => unsafe { msg_send![super(self), keyDown: event] },
            }
        }

        #[unsafe(method(performKeyEquivalent:))]
        fn perform_key_equivalent(&self, event: &NSEvent) -> bool {
            let command = event.modifierFlags().contains(NSEventModifierFlags::Command);
            let handled = if let Some(browser) = self.ivars().browser.load() {
                if command && event.keyCode() == keys::F {
                    if let (Some(window), Some(search)) = (self.window(), browser.ivars().search.get()) {
                        window.makeFirstResponder(Some(search));
                    }
                    true
                } else if command && event.keyCode() == keys::W {
                    if let Some(window) = self.window() {
                        window.close();
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            };
            handled || unsafe { msg_send![super(self), performKeyEquivalent: event] }
        }
    }
);

impl Tiles {
    /// Menu for the selected screenshot under the pointer. There is no menu outside screenshots.
    fn menu_at(&self, event: &NSEvent) -> Option<Retained<NSMenu>> {
        let browser = self.ivars().browser.load()?;
        self.select_at(&browser, event);
        browser.ivars().selected.get()?;
        Some(context_menu(self.mtm(), &browser))
    }

    fn select_at(&self, browser: &Browser, event: &NSEvent) {
        let point = self.convertPoint_fromView(event.locationInWindow(), None);
        let count = browser.ivars().shown.borrow().len();
        let index = grid(browser.ivars().view.get(), self.bounds().size.width).index_at(point, count);
        browser.set_selected(index);
    }

    fn move_selection(&self, browser: &Browser, key: u16) {
        let count = browser.ivars().shown.borrow().len();
        if count == 0 {
            return;
        }
        let layout = grid(browser.ivars().view.get(), self.bounds().size.width);
        let cols = layout.columns;
        let next = match browser.ivars().selected.get() {
            None => 0,
            Some(cur) => match key {
                keys::LEFT => cur.saturating_sub(1),
                keys::RIGHT => (cur + 1).min(count - 1),
                keys::UP => cur.saturating_sub(cols),
                keys::DOWN => (cur + cols).min(count - 1),
                _ => cur,
            },
        };
        browser.set_selected(Some(next));
        self.scrollRectToVisible(layout.rect(next));
    }
}

fn context_menu(mtm: MainThreadMarker, browser: &Browser) -> Retained<NSMenu> {
    let menu = NSMenu::new(mtm);
    for (title, action) in [
        ("Open in Editor", sel!(openSelected:)),
        ("Copy", sel!(copySelected:)),
        ("Show in Finder", sel!(revealSelected:)),
        ("Upload", sel!(uploadSelected:)),
        ("Move to Trash", sel!(trashSelected:)),
    ]
    .into_iter()
    .filter(|(title, _)| *title != "Upload" || settings::upload_enabled())
    {
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(title),
                Some(action),
                ns_string!(""),
            )
        };
        unsafe { item.setTarget(Some(browser)) };
        menu.addItem(&item);
    }
    menu
}

/// Draws visible cells: framed thumbnail card, hover highlight, caption and selection ring.
fn draw(browser: &Browser, width: f64, dirty: NSRect) {
    let ivars = browser.ivars();
    let view = ivars.view.get();
    let layout = grid(view, width);
    let shown = ivars.shown.borrow();
    let items = ivars.items.borrow();
    let range = layout.visible(dirty.origin.y, dirty.origin.y + dirty.size.height, shown.len());
    let paragraph = NSMutableParagraphStyle::new();
    paragraph.setLineBreakMode(NSLineBreakMode::ByTruncatingMiddle);
    let attrs = |font: Retained<NSFont>, color: &NSColor| {
        // SAFETY: the keys are system text attribute constants, they live for the whole process.
        let keys = unsafe { [NSFontAttributeName, NSForegroundColorAttributeName, NSParagraphStyleAttributeName] };
        NSDictionary::<NSString, AnyObject>::from_slices(
            &keys,
            &[&*font as &AnyObject, color as &AnyObject, &*paragraph as &AnyObject],
        )
    };
    // SAFETY: `NSFontWeightMedium` is an immutable AppKit constant.
    let name_attributes =
        attrs(NSFont::systemFontOfSize_weight(12.0, unsafe { NSFontWeightMedium }), &NSColor::labelColor());
    let detail_attributes = attrs(glass::tabular_font(11.0), &NSColor::secondaryLabelColor());
    let well_fill = NSColor::quaternarySystemFillColor();
    let well_stroke = NSColor::separatorColor();
    let hover_fill = NSColor::labelColor().colorWithAlphaComponent(0.05);
    let selected_fill = NSColor::controlAccentColor().colorWithAlphaComponent(0.14);
    let accent = NSColor::controlAccentColor();

    for (position, &index) in shown[range.clone()].iter().enumerate() {
        let position = range.start + position;
        let Some(item) = items.get(index) else { continue };
        let cell = layout.rect(position);
        let selected = ivars.selected.get() == Some(position);
        let hovered = ivars.hovered.get() == Some(position);

        let card_path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(cell, 10.0, 10.0);
        if selected {
            selected_fill.setFill();
            card_path.fill();
        } else if hovered {
            hover_fill.setFill();
            card_path.fill();
        }

        let (picture, caption) = if view == View::List {
            let side = LIST_ROW - 12.0;
            (
                NSRect::new(NSPoint::new(cell.origin.x + 8.0, cell.origin.y + 6.0), NSSize::new(side * 1.5, side)),
                NSRect::new(
                    NSPoint::new(cell.origin.x + side * 1.5 + 20.0, cell.origin.y + 11.0),
                    NSSize::new((cell.size.width - side * 1.5 - 30.0).max(0.0), 34.0),
                ),
            )
        } else {
            let pad = 6.0;
            let pic_h = (cell.size.height - CAPTION - pad).max(12.0);
            (
                NSRect::new(
                    NSPoint::new(cell.origin.x + pad, cell.origin.y + pad),
                    NSSize::new((cell.size.width - 2.0 * pad).max(12.0), pic_h),
                ),
                NSRect::new(
                    NSPoint::new(cell.origin.x + pad + 2.0, cell.origin.y + cell.size.height - CAPTION + 4.0),
                    NSSize::new((cell.size.width - 2.0 * pad - 4.0).max(0.0), CAPTION - 6.0),
                ),
            )
        };

        let well_path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(picture, 8.0, 8.0);
        well_fill.setFill();
        well_path.fill();

        if let Some(image) = browser.thumbnail(&item.entry.path, item.entry.modified) {
            let size = image.size();
            let inner = NSRect::new(
                NSPoint::new(picture.origin.x + 4.0, picture.origin.y + 4.0),
                NSSize::new((picture.size.width - 8.0).max(1.0), (picture.size.height - 8.0).max(1.0)),
            );
            let fit = (inner.size.width / size.width).min(inner.size.height / size.height);
            let (w, h) = (size.width * fit, size.height * fit);
            let rect = NSRect::new(
                NSPoint::new(
                    inner.origin.x + (inner.size.width - w) / 2.0,
                    inner.origin.y + (inner.size.height - h) / 2.0,
                ),
                NSSize::new(w, h),
            );
            NSGraphicsContext::saveGraphicsState_class();
            NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rect, 5.0, 5.0).addClip();
            unsafe {
                image.drawInRect_fromRect_operation_fraction_respectFlipped_hints(
                    rect,
                    NSRect::ZERO,
                    NSCompositingOperation::SourceOver,
                    1.0,
                    true,
                    None,
                );
            }
            NSGraphicsContext::restoreGraphicsState_class();
        }

        if selected {
            well_path.setLineWidth(2.0);
            accent.setStroke();
            well_path.stroke();
        } else {
            well_path.setLineWidth(0.5);
            well_stroke.setStroke();
            well_path.stroke();
        }

        let name = NSString::from_str(&item.entry.name());
        let detail = NSString::from_str(&format!("{}  {}", item.date, item.time));
        let line = NSRect::new(caption.origin, NSSize::new(caption.size.width, 16.0));
        let below =
            NSRect::new(NSPoint::new(caption.origin.x, caption.origin.y + 16.0), NSSize::new(caption.size.width, 15.0));
        let options = NSStringDrawingOptions::UsesLineFragmentOrigin | NSStringDrawingOptions::TruncatesLastVisibleLine;
        unsafe {
            name.drawWithRect_options_attributes_context(line, options, Some(&name_attributes), None);
            detail.drawWithRect_options_attributes_context(below, options, Some(&detail_attributes), None);
        }
    }
}

/// Deletes the library index with its recognized text and all cached thumbnails. Screenshot files stay.
pub fn clear_data() {
    library::clear();
    let _ = std::fs::remove_dir_all(thumbnails_directory());
    if let Some(browser) = BROWSER.with_borrow(Clone::clone) {
        browser.reload();
    }
}

/// Opens the library. On first open imports screenshots from the folder, on every open drops missing ones.
pub fn show(mtm: MainThreadMarker) {
    let settings = Settings::load();
    if !settings.library {
        let alert = NSAlert::new(mtm);
        alert.setMessageText(ns_string!("The library is turned off"));
        alert.setInformativeText(ns_string!("Turn it on to find saved screenshots by name, date and text."));
        alert.addButtonWithTitle(ns_string!("Turn On"));
        alert.addButtonWithTitle(ns_string!("Cancel"));
        NSApplication::sharedApplication(mtm).activate();
        if alert.runModal() != NSAlertFirstButtonReturn {
            return;
        }
        settings::set_flag(settings::LIBRARY, true);
    }
    if let Some(browser) = BROWSER.with_borrow(Clone::clone) {
        NSApplication::sharedApplication(mtm).activate();
        if let Some(window) = browser.ivars().window.get() {
            window.makeKeyAndOrderFront(None);
        }
        return;
    }
    let browser = build(mtm);
    BROWSER.set(Some(browser.clone()));
    browser.reload();
    let first = !library::exists();
    let directory = settings.directory;
    output::in_background(move || {
        if first {
            library::import(&directory);
        } else {
            library::prune();
            library::recognize_pending();
        }
        DispatchQueue::main().exec_async(|| {
            if let Some(browser) = BROWSER.with_borrow(Clone::clone) {
                browser.reload();
            }
        });
    });
}

fn build(mtm: MainThreadMarker) -> Retained<Browser> {
    let view = settings::string(VIEW_KEY)
        .and_then(|text| text.parse::<usize>().ok())
        .and_then(|index| View::ALL.get(index).copied())
        .unwrap_or(View::Medium);
    let ivars = BrowserIvars {
        items: RefCell::new(Vec::new()),
        shown: RefCell::new(Vec::new()),
        view: Cell::new(view),
        selected: Cell::new(None),
        hovered: Cell::new(None),
        thumbnails: RefCell::new(HashMap::new()),
        loaded: RefCell::new(VecDeque::new()),
        loading: RefCell::new(HashSet::new()),
        window: OnceCell::new(),
        scroll: OnceCell::new(),
        tiles: OnceCell::new(),
        search: OnceCell::new(),
        segments: OnceCell::new(),
        empty: OnceCell::new(),
    };
    let browser: Retained<Browser> = unsafe { msg_send![super(Browser::alloc(mtm).set_ivars(ivars)), init] };
    let size = NSSize::new(920.0, 640.0);
    let window: Retained<NSWindow> = unsafe {
        msg_send![
            NSWindow::alloc(mtm),
            initWithContentRect: NSRect::new(NSPoint::ZERO, size),
            styleMask: NSWindowStyleMask::Titled
                | NSWindowStyleMask::Closable
                | NSWindowStyleMask::Miniaturizable
                | NSWindowStyleMask::Resizable
                | NSWindowStyleMask::FullSizeContentView,
            backing: NSBackingStoreType::Buffered,
            defer: false,
        ]
    };
    // The window holds BROWSER through the controller, otherwise close() would free it a second time.
    unsafe { window.setReleasedWhenClosed(false) };
    window.setTitle(ns_string!("Library"));
    window.setContentMinSize(NSSize::new(560.0, 340.0));
    window.setDelegate(Some(ProtocolObject::from_ref(&*browser)));

    // Build view-mode segmented control before the toolbar delegate asks for it.
    let titles: Vec<_> = ["Small", "Medium", "Large", "List"].iter().map(|t| NSString::from_str(t)).collect();
    let segments = unsafe {
        NSSegmentedControl::segmentedControlWithLabels_trackingMode_target_action(
            &NSArray::from_retained_slice(&titles),
            NSSegmentSwitchTracking::SelectOne,
            Some(&browser),
            Some(sel!(viewChanged:)),
            mtm,
        )
    };
    segments.setSelectedSegment(View::ALL.iter().position(|v| *v == view).unwrap_or(1) as isize);
    let _ = browser.ivars().segments.set(segments);

    let toolbar = NSToolbar::initWithIdentifier(NSToolbar::alloc(mtm), ns_string!("KadroLibrary"));
    toolbar.setDisplayMode(NSToolbarDisplayMode::IconOnly);
    toolbar.setDelegate(Some(ProtocolObject::from_ref(&*browser)));
    window.setToolbar(Some(&toolbar));
    window.setToolbarStyle(NSWindowToolbarStyle::Unified);

    let root = NSView::initWithFrame(NSView::alloc(mtm), NSRect::new(NSPoint::ZERO, size));
    let scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), NSRect::new(NSPoint::ZERO, size));
    scroll.setHasVerticalScroller(true);
    scroll.setDrawsBackground(false);
    scroll.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    let tiles: Retained<Tiles> = unsafe {
        msg_send![
            super(Tiles::alloc(mtm).set_ivars(TilesIvars { browser: Weak::from_retained(&browser) })),
            initWithFrame: NSRect::new(NSPoint::ZERO, scroll.contentSize())
        ]
    };
    let tracking = unsafe {
        NSTrackingArea::initWithRect_options_owner_userInfo(
            NSTrackingArea::alloc(),
            NSRect::ZERO,
            NSTrackingAreaOptions::MouseMoved
                | NSTrackingAreaOptions::MouseEnteredAndExited
                | NSTrackingAreaOptions::ActiveInKeyWindow
                | NSTrackingAreaOptions::InVisibleRect,
            Some(&tiles),
            None,
        )
    };
    tiles.addTrackingArea(&tracking);
    scroll.setDocumentView(Some(&tiles));
    root.addSubview(&scroll);

    // Centered empty state shown when no screenshots exist or a search matches nothing.
    let icon = NSImageView::new(mtm);
    icon.setContentTintColor(Some(&NSColor::tertiaryLabelColor()));
    icon.widthAnchor().constraintEqualToConstant(36.0).setActive(true);
    icon.heightAnchor().constraintEqualToConstant(36.0).setActive(true);
    let title = NSTextField::labelWithString(ns_string!("No screenshots yet"), mtm);
    title.setFont(Some(&assets::semibold_font(15.0)));
    title.setAlignment(NSTextAlignment::Center);
    let subtitle = NSTextField::labelWithString(ns_string!("Saved screenshots appear here automatically."), mtm);
    subtitle.setFont(Some(&assets::font(13.0)));
    subtitle.setTextColor(Some(&NSColor::secondaryLabelColor()));
    subtitle.setAlignment(NSTextAlignment::Center);
    let clear_button = unsafe {
        NSButton::buttonWithTitle_target_action(
            ns_string!("Clear Search"),
            Some(&browser),
            Some(sel!(clearSearch:)),
            mtm,
        )
    };
    clear_button.setHidden(true);
    let empty_stack = NSStackView::stackViewWithViews(
        &NSArray::from_retained_slice(&[
            Retained::into_super(Retained::into_super(icon.clone())),
            Retained::into_super(Retained::into_super(title.clone())),
            Retained::into_super(Retained::into_super(subtitle.clone())),
            Retained::into_super(Retained::into_super(clear_button.clone())),
        ]),
        mtm,
    );
    empty_stack.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
    empty_stack.setAlignment(NSLayoutAttribute::CenterX);
    empty_stack.setSpacing(6.0);
    empty_stack.setCustomSpacing_afterView(10.0, &icon);
    empty_stack.setCustomSpacing_afterView(12.0, &subtitle);
    empty_stack.setTranslatesAutoresizingMaskIntoConstraints(false);
    empty_stack.setHidden(true);
    root.addSubview(&empty_stack);
    empty_stack.centerXAnchor().constraintEqualToAnchor(&root.centerXAnchor()).setActive(true);
    empty_stack.centerYAnchor().constraintEqualToAnchor_constant(&root.centerYAnchor(), -26.0).setActive(true);

    window.setContentView(Some(&root));
    window.center();
    NSApplication::sharedApplication(mtm).activate();
    window.makeKeyAndOrderFront(None);
    window.makeFirstResponder(Some(&tiles));

    let _ = browser.ivars().window.set(window);
    let _ = browser.ivars().scroll.set(scroll);
    let _ = browser.ivars().tiles.set(tiles);
    let _ = browser.ivars().empty.set(EmptyState { container: empty_stack, icon, title, subtitle, clear_button });
    browser
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_fills_the_width_and_finds_cells_under_the_pointer() {
        // 3 columns of 180 and gaps of 12 fit into 600, the excess is shared between them
        let medium = grid(View::Medium, 600.0);
        assert_eq!(medium.columns, 3);
        assert!((medium.cell.width - (600.0 - 12.0) / 3.0 + 12.0).abs() < 1e-9);
        let second_row = medium.rect(4);
        assert_eq!(second_row.origin.x, 12.0 + medium.cell.width + 12.0);
        let center = NSPoint::new(second_row.origin.x + 10.0, second_row.origin.y + 10.0);
        assert_eq!(medium.index_at(center, 10), Some(4));
        // gap between cells and empty space after the last screenshot
        assert_eq!(medium.index_at(NSPoint::new(5.0, 5.0), 10), None);
        assert_eq!(medium.index_at(center, 4), None);
        // narrow window gives one column, the list is always one
        assert_eq!(grid(View::Large, 200.0).columns, 1);
        assert_eq!(grid(View::List, 900.0), Grid { columns: 1, cell: NSSize::new(900.0, LIST_ROW) });
    }

    #[test]
    fn only_rows_in_the_visible_band_are_drawn() {
        let list = grid(View::List, 500.0);
        assert_eq!(list.height(3), 3.0 * (LIST_ROW + 12.0) + 12.0);
        // band from 200 to 330 touches rows 2 - 5
        assert_eq!(list.visible(200.0, 330.0, 1000), 2..6);
        assert_eq!(list.visible(200.0, 330.0, 4), 2..4);
    }
}
