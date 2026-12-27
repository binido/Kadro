//! Settings window: tabs with capture, editor, upload options and keyboard shortcuts.

use std::cell::{Cell, OnceCell, RefCell};

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSApplication, NSBeep, NSBezelStyle, NSButton, NSCellImagePosition, NSColor,
    NSColorSpace, NSColorWell, NSColorWellStyle, NSControl, NSControlStateValueOff, NSControlStateValueOn,
    NSControlTextEditingDelegate, NSEvent, NSEventModifierFlags, NSFontAttributeName, NSForegroundColorAttributeName,
    NSGridCell, NSGridCellPlacement, NSGridView, NSImageView, NSLayoutAttribute, NSLineBreakMode, NSMenu, NSMenuItem,
    NSModalResponseOK, NSOpenPanel, NSPasteboard, NSPasteboardTypeString, NSPopUpButton, NSResponder,
    NSSecureTextField, NSStackView, NSTabView, NSTabViewController, NSTabViewControllerTabStyle, NSTabViewItem,
    NSTextAlignment, NSTextField, NSTextFieldDelegate, NSUserInterfaceItemIdentification,
    NSUserInterfaceLayoutOrientation, NSView, NSViewController, NSWindow, NSWindowCollectionBehavior,
    NSWindowStyleMask, NSWindowToolbarStyle, NSWorkspace,
};
use objc2_foundation::{
    NSArray, NSAttributedString, NSDictionary, NSLocale, NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRange,
    NSRect, NSSize, NSString, NSURL, ns_string,
};
use objc2_service_management::{SMAppService, SMAppServiceStatus};

use kadro_ipc::protocol::{self, ClientConfigFormat};

use crate::hotkeys::{self, Action, Shortcut};
use crate::settings::{
    self, AfterCapture, Choice, Confirmation, Cursor, DEFAULT_FILE_NAME_TEMPLATE, DefaultZoom, EscAction, Format,
    LibraryLimit, LinkExpiry, LinkKind, LinkPolicy, PreviewHiding, ScrollLimit, ScrollSpeed, Settings,
    WindowBackground,
};
use crate::{assets, glass, keys, library, mcp, output, recognize, updates, upload};

const MARGIN: f64 = 24.0;
const FIELD_WIDTH: f64 = 240.0;
/// Largest window content width it can be stretched to.
const MAX_WIDTH: f64 = 1000.0;
const SHORTCUT_WIDTH: f64 = 140.0;
const REPOSITORY_URL: &str = "https://github.com/binido/Kadro";
const LICENSE_URL: &str = "https://github.com/binido/Kadro/blob/main/LICENSE";
const KEYBOARD_SETTINGS_URL: &str = "x-apple.systempreferences:com.apple.Keyboard-Settings.extension";
const FONT_SIZE: f64 = 13.0;

thread_local! {
    static WINDOW: RefCell<Option<Retained<NSWindow>>> = const { RefCell::new(None) };
    // Each window has its own controller, because it holds references to that window's controls.
    static CONTROLLER: RefCell<Option<Retained<Controller>>> = const { RefCell::new(None) };
}

#[derive(Default)]
struct ControllerIvars {
    /// "Nothing" radio button in the choice of what to show after a screenshot.
    show_nothing: OnceCell<Retained<NSButton>>,
    copy: OnceCell<Retained<NSButton>>,
    save: OnceCell<Retained<NSButton>>,
    hide_preview: RefCell<Vec<Retained<NSButton>>>,
    confirm_without_preview: RefCell<Vec<Retained<NSButton>>>,
    window_color: OnceCell<Retained<NSColorWell>>,
    directory: OnceCell<Retained<NSButton>>,
    file_name_preview: OnceCell<Retained<NSTextField>>,
    library_limit: RefCell<Vec<Retained<NSButton>>>,
    clear_library: OnceCell<Retained<NSButton>>,
    link_expiry: RefCell<Vec<Retained<NSButton>>>,
    public_url: OnceCell<Retained<NSTextField>>,
    test_button: OnceCell<Retained<NSButton>>,
    /// Result of the storage connection check.
    test_status: OnceCell<Retained<NSTextField>>,
    mcp_status: OnceCell<Retained<NSTextField>>,
    mcp_clients: OnceCell<Retained<NSTextField>>,
    mcp_revoke: OnceCell<Retained<NSButton>>,
    shortcuts: RefCell<Vec<Retained<ShortcutButton>>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ControllerIvars]
    struct Controller;

    unsafe impl NSObjectProtocol for Controller {}

    unsafe impl NSControlTextEditingDelegate for Controller {
        // Fields are saved on every change, there is no separate button. The field identifier is the settings
        // key, for access keys it is the Keychain item name, the name template has none.
        #[unsafe(method(controlTextDidChange:))]
        fn control_text_did_change(&self, notification: &NSNotification) {
            let Some(field) = notification.object().and_then(|o| o.downcast::<NSTextField>().ok()) else { return };
            let value = field.stringValue().to_string();
            match field.identifier().map(|id| id.to_string()) {
                Some(id) if id == upload::ACCESS_KEY || id == upload::SECRET_KEY => {
                    if let (Err(status), Some(label)) = (upload::set_secret(&id, value.trim()), self.ivars().test_status.get())
                    {
                        label.setStringValue(&NSString::from_str(&format!(
                            "Couldn't save the key in the Keychain (error {status})."
                        )));
                    }
                }
                Some(key) => settings::set_string(&key, &value),
                None => {
                    settings::set_string(settings::FILE_NAME_TEMPLATE, &value);
                    self.update_file_name_preview();
                }
            }
        }
    }

    unsafe impl NSTextFieldDelegate for Controller {}

    impl Controller {
        #[unsafe(method(toggleDestination:))]
        fn toggle_destination(&self, _sender: &NSButton) {
            let [copy, save] = self.destinations();
            settings::set_flag(settings::COPY_TO_CLIPBOARD, is_on(copy));
            settings::set_flag(settings::SAVE_TO_FILE, is_on(save));
            self.update_destinations();
        }

        #[unsafe(method(changeAfterCapture:))]
        fn change_after_capture(&self, sender: &NSButton) {
            store_choice::<AfterCapture>(sender);
            self.update_destinations();
            self.update_capture_controls();
        }

        #[unsafe(method(changeEscAction:))]
        fn change_esc_action(&self, sender: &NSButton) {
            store_choice::<EscAction>(sender);
        }

        #[unsafe(method(changeDefaultZoom:))]
        fn change_default_zoom(&self, sender: &NSButton) {
            store_choice::<DefaultZoom>(sender);
        }

        #[unsafe(method(toggleEditorOnTop:))]
        fn toggle_editor_on_top(&self, sender: &NSButton) {
            settings::set_flag(settings::EDITOR_ON_TOP, is_on(sender));
        }

        #[unsafe(method(toggleScrollZoom:))]
        fn toggle_scroll_zoom(&self, sender: &NSButton) {
            settings::set_flag(settings::EDITOR_SCROLL_ZOOM, is_on(sender));
        }

        #[unsafe(method(changePreviewHiding:))]
        fn change_preview_hiding(&self, sender: &NSButton) {
            store_choice::<PreviewHiding>(sender);
        }

        #[unsafe(method(changeConfirmation:))]
        fn change_confirmation(&self, sender: &NSButton) {
            store_choice::<Confirmation>(sender);
        }

        #[unsafe(method(changeWindowBackground:))]
        fn change_window_background(&self, sender: &NSButton) {
            store_choice::<WindowBackground>(sender);
            self.update_capture_controls();
        }

        #[unsafe(method(changeRecognitionLanguage:))]
        fn change_recognition_language(&self, sender: &NSPopUpButton) {
            // The first item is the system languages, the rest follow `recognize::languages` order.
            let index = sender.indexOfSelectedItem();
            let language = usize::try_from(index - 1).ok().and_then(|i| recognize::languages().get(i).cloned());
            settings::set_string(settings::RECOGNITION_LANGUAGE, language.as_deref().unwrap_or(""));
        }

        #[unsafe(method(changeScrollLimit:))]
        fn change_scroll_limit(&self, sender: &NSButton) {
            store_choice::<ScrollLimit>(sender);
        }

        #[unsafe(method(changeScrollSpeed:))]
        fn change_scroll_speed(&self, sender: &NSButton) {
            store_choice::<ScrollSpeed>(sender);
        }

        #[unsafe(method(toggleScrollReverse:))]
        fn toggle_scroll_reverse(&self, sender: &NSButton) {
            settings::set_flag(settings::SCROLL_REVERSE, is_on(sender));
        }

        #[unsafe(method(changeLinkKind:))]
        fn change_link_kind(&self, sender: &NSButton) {
            store_choice::<LinkKind>(sender);
            self.update_upload_controls();
        }

        #[unsafe(method(changeLinkExpiry:))]
        fn change_link_expiry(&self, sender: &NSButton) {
            store_choice::<LinkExpiry>(sender);
        }

        // The check goes over the network, so off the main thread, and the result is written under the button.
        #[unsafe(method(testUpload:))]
        fn test_upload(&self, _sender: &NSButton) {
            let Some(status) = self.ivars().test_status.get() else { return };
            let storage = upload::Storage::load();
            if !storage.is_configured() {
                status.setTextColor(Some(&NSColor::systemRedColor()));
                return status.setStringValue(ns_string!("Fill in the bucket and both keys first."));
            }
            if let Some(button) = self.ivars().test_button.get() {
                button.setEnabled(false);
                button.setTitle(ns_string!("Testing…"));
            }
            status.setTextColor(Some(&NSColor::secondaryLabelColor()));
            status.setStringValue(ns_string!("Checking bucket access…"));
            output::in_background(move || {
                let result = storage.test();
                dispatch2::DispatchQueue::main().exec_async(move || {
                    let (ok, text) = match result {
                        Ok(()) => (true, "Connection works: Kadro can upload to this bucket.".to_string()),
                        Err(message) => (false, message),
                    };
                    CONTROLLER.with_borrow(|c| {
                        let Some(c) = c.as_ref() else { return };
                        if let Some(button) = c.ivars().test_button.get() {
                            button.setEnabled(true);
                            button.setTitle(ns_string!("Test Connection"));
                        }
                        if let Some(status) = c.ivars().test_status.get() {
                            let color = if ok { NSColor::systemGreenColor() } else { NSColor::systemRedColor() };
                            status.setTextColor(Some(&color));
                            status.setStringValue(&NSString::from_str(&text));
                        }
                    });
                });
            });
        }

        #[unsafe(method(toggleHideIcon:))]
        fn toggle_hide_icon(&self, sender: &NSButton) {
            settings::set_flag(settings::HIDE_ICON, is_on(sender));
            crate::set_icon_visible(!is_on(sender));
        }

        #[unsafe(method(toggleUpload:))]
        fn toggle_upload(&self, sender: &NSButton) {
            settings::set_flag(settings::UPLOAD_ENABLED, is_on(sender));
            hotkeys::register_all();
            rebuild_later();
        }

        #[unsafe(method(toggleLinks:))]
        fn toggle_links(&self, sender: &NSButton) {
            settings::set_flag(settings::LINKS_ENABLED, is_on(sender));
            rebuild_later();
        }

        #[unsafe(method(toggleMcp:))]
        fn toggle_mcp(&self, sender: &NSButton) {
            let enabled = is_on(sender);
            settings::set_flag(settings::MCP_ENABLED, enabled);
            if enabled {
                mcp::start();
            } else {
                mcp::stop();
            }
            rebuild_later();
        }

        #[unsafe(method(showMcpCopyMenu:))]
        fn show_mcp_copy_menu(&self, sender: &NSButton) {
            let mtm = self.mtm();
            let menu = NSMenu::new(mtm);
            for (tag, title) in [
                (0isize, "Copy for Claude Code"),
                (1, "Copy for Codex"),
                (2, "Copy for OpenCode"),
                (3, "Copy JSON Configuration"),
            ] {
                let item = unsafe {
                    menu.addItemWithTitle_action_keyEquivalent(
                        &NSString::from_str(title),
                        Some(sel!(copyMcpConfig:)),
                        ns_string!(""),
                    )
                };
                unsafe { item.setTarget(Some(self)) };
                item.setTag(tag);
            }
            let origin = NSPoint::new(0.0, sender.bounds().size.height + 4.0);
            menu.popUpMenuPositioningItem_atLocation_inView(None, origin, Some(sender));
        }

        #[unsafe(method(copyMcpConfig:))]
        fn copy_mcp_config(&self, sender: &NSMenuItem) {
            let (format, label) = match sender.tag() {
                0 => (ClientConfigFormat::ClaudeCode, "Claude Code"),
                1 => (ClientConfigFormat::Codex, "Codex"),
                2 => (ClientConfigFormat::OpenCode, "OpenCode"),
                _ => (ClientConfigFormat::GenericJson, "JSON"),
            };
            let snippet = protocol::client_config_snippet(format, &mcp::suggested_binary_path());
            let pasteboard = NSPasteboard::generalPasteboard();
            pasteboard.clearContents();
            // SAFETY: the system pasteboard string type constant lives for the whole process.
            pasteboard.setString_forType(&NSString::from_str(&snippet), unsafe { NSPasteboardTypeString });
            if let Some(status) = self.ivars().mcp_status.get() {
                status.setTextColor(Some(&NSColor::systemGreenColor()));
                status.setStringValue(&NSString::from_str(&format!("Copied {label} configuration to clipboard.")));
            }
        }

        #[unsafe(method(revokeMcpPermissions:))]
        fn revoke_mcp_permissions(&self, _sender: &NSButton) {
            let alert = NSAlert::new(self.mtm());
            alert.setMessageText(ns_string!("Revoke MCP client permissions?"));
            alert.setInformativeText(ns_string!(
                "Kadro disconnects all active MCP sessions and clears all remembered \"Always Allow\" clients. Clients will have to be approved again."
            ));
            alert.addButtonWithTitle(ns_string!("Revoke"));
            alert.addButtonWithTitle(ns_string!("Cancel"));
            if alert.runModal() == NSAlertFirstButtonReturn {
                mcp::revoke_all();
                self.update_mcp_controls();
            }
        }

        // The action index in Action::ALL is in the checkbox tag.
        #[unsafe(method(toggleAction:))]
        fn toggle_action(&self, sender: &NSButton) {
            let Some(action) = usize::try_from(sender.tag()).ok().and_then(|i| Action::ALL.get(i).copied()) else {
                return;
            };
            action.set_enabled(is_on(sender));
            hotkeys::register_all();
            for button in self.ivars().shortcuts.borrow().iter().filter(|b| b.action() == action) {
                button.setEnabled(action.is_enabled());
            }
        }

        #[unsafe(method(changeLinkPolicy:))]
        fn change_link_policy(&self, sender: &NSButton) {
            store_choice::<LinkPolicy>(sender);
        }

        #[unsafe(method(toggleCheckUpdates:))]
        fn toggle_check_updates(&self, sender: &NSButton) {
            settings::set_flag(settings::CHECK_UPDATES, is_on(sender));
        }

        #[unsafe(method(checkUpdatesNow:))]
        fn check_updates_now(&self, _sender: &NSButton) {
            updates::check(true);
        }

        #[unsafe(method(toggleLibrary:))]
        fn toggle_library(&self, sender: &NSButton) {
            settings::set_flag(settings::LIBRARY, is_on(sender));
            self.update_saving_controls();
        }

        #[unsafe(method(clearLibrary:))]
        fn clear_library(&self, _sender: &NSButton) {
            let alert = NSAlert::new(self.mtm());
            alert.setMessageText(ns_string!("Clear library data?"));
            alert.setInformativeText(ns_string!(
                "Kadro forgets the recognized text and thumbnails of all screenshots. The screenshot files stay where they are."
            ));
            alert.addButtonWithTitle(ns_string!("Clear"));
            alert.addButtonWithTitle(ns_string!("Cancel"));
            if alert.runModal() == NSAlertFirstButtonReturn {
                crate::browser::clear_data();
            }
        }

        #[unsafe(method(changeLibraryLimit:))]
        fn change_library_limit(&self, sender: &NSButton) {
            store_choice::<LibraryLimit>(sender);
        }

        #[unsafe(method(toggleSingleLine:))]
        fn toggle_single_line(&self, sender: &NSButton) {
            settings::set_flag(settings::RECOGNITION_SINGLE_LINE, is_on(sender));
        }

        #[unsafe(method(changeWindowColor:))]
        fn change_window_color(&self, sender: &NSColorWell) {
            if let Some(rgb) = sender.color().colorUsingColorSpace(&NSColorSpace::sRGBColorSpace()) {
                let byte = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
                let hex = format!("#{:02X}{:02X}{:02X}", byte(rgb.redComponent()), byte(rgb.greenComponent()), byte(rgb.blueComponent()));
                settings::set_string(settings::WINDOW_COLOR, &hex);
            }
        }

        #[unsafe(method(changeFormat:))]
        fn change_format(&self, sender: &NSButton) {
            store_choice::<Format>(sender);
            self.update_file_name_preview();
        }

        #[unsafe(method(changeCursor:))]
        fn change_cursor(&self, sender: &NSButton) {
            store_choice::<Cursor>(sender);
        }

        #[unsafe(method(chooseDirectory:))]
        fn choose_directory(&self, _sender: &NSButton) {
            let panel = NSOpenPanel::openPanel(self.mtm());
            panel.setCanChooseDirectories(true);
            panel.setCanChooseFiles(false);
            panel.setCanCreateDirectories(true);
            let current = Settings::load().directory;
            panel.setDirectoryURL(Some(&NSURL::fileURLWithPath(&NSString::from_str(&current.to_string_lossy()))));
            if panel.runModal() != NSModalResponseOK {
                return;
            }
            if let Some(path) = panel.URL().and_then(|url| url.path()) {
                settings::set_string(settings::DIRECTORY, &path.to_string());
                if let Some(button) = self.ivars().directory.get() {
                    button.setTitle(&NSString::from_str(&display_path(&path.to_string())));
                }
                offer_reindex(self.mtm(), std::path::PathBuf::from(path.to_string()));
            }
        }

        #[unsafe(method(openKeyboardSettings:))]
        fn open_keyboard_settings(&self, _sender: &NSButton) {
            if let Some(url) = NSURL::URLWithString(ns_string!(KEYBOARD_SETTINGS_URL)) {
                NSWorkspace::sharedWorkspace().openURL(&url);
            }
        }

        // The link address is in the button identifier.
        #[unsafe(method(openLink:))]
        fn open_link(&self, sender: &NSButton) {
            if let Some(url) = sender.identifier().and_then(|address| NSURL::URLWithString(&address)) {
                NSWorkspace::sharedWorkspace().openURL(&url);
            }
        }

        #[unsafe(method(toggleDownscale:))]
        fn toggle_downscale(&self, sender: &NSButton) {
            settings::set_flag(settings::DOWNSCALE_RETINA, is_on(sender));
        }

        #[unsafe(method(toggleLaunchAtLogin:))]
        fn toggle_launch_at_login(&self, sender: &NSButton) {
            let service = unsafe { SMAppService::mainAppService() };
            let result = if is_on(sender) {
                unsafe { service.registerAndReturnError() }
            } else {
                unsafe { service.unregisterAndReturnError() }
            };
            if let Err(error) = result {
                sender.setState(state(launches_at_login()));
                let alert = NSAlert::new(self.mtm());
                alert.setMessageText(ns_string!("Couldn't change Launch at Login"));
                alert.setInformativeText(&error.localizedDescription());
                alert.runModal();
            }
        }
    }
);

impl Controller {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ControllerIvars::default());
        unsafe { msg_send![super(this), init] }
    }

    fn destinations(&self) -> [&NSButton; 2] {
        let ivars = self.ivars();
        [&ivars.copy, &ivars.save].map(|cell| &**cell.get().expect("built with the window"))
    }

    /// A screenshot has to go somewhere: preview, editor, clipboard or file.
    /// So the last enabled one of them cannot be turned off.
    fn update_destinations(&self) {
        let buttons = self.destinations();
        let shows = Settings::load().after_capture != AfterCapture::Nothing;
        let on = buttons.iter().filter(|b| is_on(b)).count();
        for button in buttons {
            button.setEnabled(shows || !(is_on(button) && on == 1));
        }
        if let Some(nothing) = self.ivars().show_nothing.get() {
            nothing.setEnabled(on > 0);
        }
    }

    /// Enables conditional capture controls only when their parent mode applies.
    fn update_capture_controls(&self) {
        let current = Settings::load();
        let preview_on = current.after_capture == AfterCapture::Preview;
        let nothing_on = current.after_capture == AfterCapture::Nothing;
        for button in self.ivars().hide_preview.borrow().iter() {
            button.setEnabled(preview_on);
        }
        for button in self.ivars().confirm_without_preview.borrow().iter() {
            button.setEnabled(nothing_on);
        }
        if let Some(color) = self.ivars().window_color.get() {
            color.setHidden(current.window_background != WindowBackground::Color);
        }
    }

    fn update_saving_controls(&self) {
        let on = Settings::load().library;
        for button in self.ivars().library_limit.borrow().iter() {
            button.setEnabled(on);
        }
        if let Some(clear) = self.ivars().clear_library.get() {
            clear.setEnabled(on);
        }
    }

    fn update_file_name_preview(&self) {
        let Some(preview) = self.ivars().file_name_preview.get() else { return };
        let current = Settings::load();
        let example = output::preview_file_name(&current.file_name_template, current.format);
        preview.setStringValue(&NSString::from_str(&format!("Example: {example}")));
    }

    fn update_upload_controls(&self) {
        let storage = upload::Storage::load();
        let signed = storage.links == LinkKind::Presigned;
        let public = storage.links == LinkKind::Public;
        for button in self.ivars().link_expiry.borrow().iter() {
            button.setEnabled(signed);
        }
        if let Some(field) = self.ivars().public_url.get() {
            field.setEnabled(public);
        }
    }

    fn update_mcp_controls(&self) {
        let status = mcp::status();
        if let Some(label) = self.ivars().mcp_status.get() {
            let (text, color) = if let Some(err) = &status.last_error {
                (format!("Error: {err}"), NSColor::systemRedColor())
            } else if status.running {
                let count = status.connected_clients.len();
                let suffix = if count == 1 { "1 active session" } else { "active sessions" };
                let text = if count == 0 {
                    "Listening on local socket".to_string()
                } else if count == 1 {
                    format!("Listening · {suffix}")
                } else {
                    format!("Listening · {count} {suffix}")
                };
                (text, NSColor::systemGreenColor())
            } else {
                ("Stopped".to_string(), NSColor::secondaryLabelColor())
            };
            label.setTextColor(Some(&color));
            label.setStringValue(&NSString::from_str(&text));
        }
        if let Some(clients_label) = self.ivars().mcp_clients.get() {
            let connected = if status.connected_clients.is_empty() {
                "None connected".to_string()
            } else {
                status
                    .connected_clients
                    .iter()
                    .map(|c| {
                        let state = if c.authorized { "" } else { ", pending" };
                        format!("{} (PID {}{state})", c.client_name, c.peer_pid)
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let trusted = match status.trusted_client_count {
                0 => "no remembered clients".to_string(),
                1 => "1 remembered client".to_string(),
                n => format!("{n} remembered clients"),
            };
            clients_label.setStringValue(&NSString::from_str(&format!("{connected} · {trusted}")));
        }
        if let Some(revoke) = self.ivars().mcp_revoke.get() {
            revoke.setEnabled(!status.connected_clients.is_empty() || status.trusted_client_count > 0);
        }
    }
}

struct ShortcutIvars {
    action: Action,
    recording: Cell<bool>,
    /// Label under the table with a hint or the reason a shortcut was rejected.
    message: Retained<NSTextField>,
}

define_class!(
    #[unsafe(super(NSButton, NSControl, NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ShortcutIvars]
    struct ShortcutButton;

    impl ShortcutButton {
        #[unsafe(method(startRecording:))]
        fn start_recording(&self, _sender: Option<&AnyObject>) {
            hotkeys::unregister_all();
            self.ivars().recording.set(true);
            self.setBezelColor(Some(&NSColor::controlAccentColor()));
            self.set_styled_title("Type Shortcut…", &assets::semibold_font(12.5), &NSColor::whiteColor());
            if let Some(window) = self.window() {
                window.makeFirstResponder(Some(self));
            }
        }

        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        // Shortcuts with ⌘ arrive here, not in keyDown.
        #[unsafe(method(performKeyEquivalent:))]
        fn perform_key_equivalent(&self, event: &NSEvent) -> bool {
            if self.ivars().recording.get() {
                self.record(event);
                true
            } else {
                unsafe { msg_send![super(self), performKeyEquivalent: event] }
            }
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            if self.ivars().recording.get() {
                self.record(event);
            } else {
                unsafe { msg_send![super(self), keyDown: event] }
            }
        }

        #[unsafe(method(resignFirstResponder))]
        fn resign_first_responder(&self) -> bool {
            self.stop_recording();
            unsafe { msg_send![super(self), resignFirstResponder] }
        }
    }
);

impl ShortcutButton {
    fn new(mtm: MainThreadMarker, action: Action, message: &NSTextField) -> Retained<Self> {
        let ivars = ShortcutIvars { action, recording: Cell::new(false), message: message.retain() };
        let this = Self::alloc(mtm).set_ivars(ivars);
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        unsafe {
            this.setTarget(Some(&this));
            this.setAction(Some(sel!(startRecording:)));
        }
        this.setBezelStyle(NSBezelStyle::Push);
        this.setFont(Some(&assets::font(FONT_SIZE)));
        this.refresh_title();
        this
    }

    fn action(&self) -> Action {
        self.ivars().action
    }

    fn refresh_title(&self) {
        self.setBezelColor(None);
        match self.action().shortcut() {
            Some(shortcut) => {
                self.set_styled_title(&shortcut.display(), &glass::semibold_tabular_font(12.5), &NSColor::labelColor());
            }
            None => {
                self.set_styled_title("Record Shortcut", &assets::font(12.5), &NSColor::secondaryLabelColor());
            }
        }
    }

    fn set_styled_title(&self, text: &str, font: &objc2_app_kit::NSFont, color: &NSColor) {
        // SAFETY: system text attribute keys live for the whole process.
        let keys = unsafe { [NSFontAttributeName, NSForegroundColorAttributeName] };
        let attrs = NSDictionary::<NSString, AnyObject>::from_slices(&keys, &[font as &AnyObject, color as &AnyObject]);
        // SAFETY: `attrs` contains valid `NSAttributedString` keys and AppKit values.
        let styled = unsafe {
            NSAttributedString::initWithString_attributes(
                NSAttributedString::alloc(),
                &NSString::from_str(text),
                Some(&attrs),
            )
        };
        self.setAttributedTitle(&styled);
    }

    fn show_message(&self, text: &str) {
        Self::show(&self.ivars().message, text);
    }

    /// Writes under the table why a shortcut was rejected, or a hint if `text` is empty.
    fn show(message: &NSTextField, text: &str) {
        let (text, color) = if text.is_empty() {
            ("Click a shortcut and press new keys. ⌫ clears it, Esc cancels.", NSColor::secondaryLabelColor())
        } else {
            (text, NSColor::systemRedColor())
        };
        message.setStringValue(&NSString::from_str(text));
        message.setTextColor(Some(&color));
    }

    fn stop_recording(&self) {
        if self.ivars().recording.replace(false) {
            self.refresh_title();
            hotkeys::register_all();
        }
    }

    fn record(&self, event: &NSEvent) {
        let key_code = event.keyCode();
        let flags = event.modifierFlags();
        let plain = !flags.intersects(
            NSEventModifierFlags::Command
                | NSEventModifierFlags::Option
                | NSEventModifierFlags::Control
                | NSEventModifierFlags::Shift,
        );
        if plain && key_code == keys::ESCAPE {
            self.show_message("");
            return self.stop_recording();
        }
        if plain && [keys::DELETE, keys::FORWARD_DELETE].contains(&key_code) {
            self.action().set_shortcut(None);
            self.show_message("");
            return self.stop_recording();
        }

        let shortcut = Shortcut::from_event(key_code, flags);
        if !shortcut.is_usable() {
            NSBeep();
            return self.show_message("Add ⌘, ⌃ or ⌥ to the shortcut.");
        }
        match hotkeys::conflict(self.action(), shortcut) {
            Some(conflict) => {
                NSBeep();
                self.show_message(&format!("{} {conflict}", shortcut.display()));
            }
            None => {
                self.action().set_shortcut(Some(shortcut));
                self.show_message("");
                self.stop_recording();
            }
        }
    }
}

/// Shows the settings window, creating it on first open.
pub fn show(mtm: MainThreadMarker) {
    let window = WINDOW.with_borrow_mut(|slot| slot.get_or_insert_with(|| build_window(mtm)).clone());
    NSApplication::sharedApplication(mtm).activate();
    window.makeKeyAndOrderFront(None);
}

/// Refreshes the MCP status and connected client summary if the settings window is open.
pub fn refresh_mcp_status() {
    CONTROLLER.with_borrow(|c| {
        if let Some(controller) = c.as_ref() {
            controller.update_mcp_controls();
        }
    });
}

/// Rebuilds the window in the same place after a checkbox showed or hid part of the settings.
/// Deferred to the next loop, otherwise the window would close in the middle of handling a click on its own checkbox.
fn rebuild_later() {
    dispatch2::DispatchQueue::main().exec_async(|| {
        let Some(mtm) = MainThreadMarker::new() else { return };
        let Some(old) = WINDOW.take() else { return };
        let frame = old.frame();
        old.close();
        let window = build_window(mtm);
        window.setFrameTopLeftPoint(NSPoint::new(frame.origin.x, frame.origin.y + frame.size.height));
        window.makeKeyAndOrderFront(None);
        WINDOW.set(Some(window));
    });
}

define_class!(
    /// Settings tabs that remember the last opened one.
    #[unsafe(super(NSTabViewController, NSViewController, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    struct Tabs;

    impl Tabs {
        // A new tab gets the current window width, otherwise the window jumps to the width the tab was created with.
        #[unsafe(method(tabView:willSelectTabViewItem:))]
        fn will_select(&self, tab_view: &NSTabView, item: Option<&NSTabViewItem>) {
            let page = item.and_then(|item| item.viewController(self.mtm()));
            if let (Some(page), Some(window)) = (page, self.view().window()) {
                let width = window.contentView().map_or(0.0, |view| view.frame().size.width);
                let height = page.preferredContentSize().height;
                page.setPreferredContentSize(NSSize::new(width, height));
                limit(&window, window.contentMinSize().width, height);
            }
            unsafe {
                let _: () = msg_send![super(self), tabView: tab_view, willSelectTabViewItem: item];
            }
        }

        #[unsafe(method(tabView:didSelectTabViewItem:))]
        fn did_select(&self, tab_view: &NSTabView, item: Option<&NSTabViewItem>) {
            unsafe {
                let _: () = msg_send![super(self), tabView: tab_view, didSelectTabViewItem: item];
            }
            if let Some(item) = item {
                settings::set_string(settings::SETTINGS_TAB, &item.label().to_string());
            }
        }
    }
);

fn build_window(mtm: MainThreadMarker) -> Retained<NSWindow> {
    let controller = Controller::new(mtm);
    CONTROLLER.set(Some(controller.clone()));
    // Read before the tabs, because the first added tab gets selected and writes its name.
    let last = settings::string(settings::SETTINGS_TAB).unwrap_or_default();
    let tabs: Retained<Tabs> = unsafe { msg_send![Tabs::alloc(mtm), init] };
    tabs.setTabStyle(NSTabViewControllerTabStyle::Toolbar);
    let mut pages = vec![
        ("General", assets::SLIDERS, general_tab(mtm, &controller)),
        ("Capture", assets::CAMERA, capture_tab(mtm, &controller)),
        ("Saving", assets::FOLDER_DOWN, saving_tab(mtm, &controller)),
        ("Editor", assets::SQUARE_PEN, editor_tab(mtm, &controller)),
    ];
    if settings::upload_enabled() {
        pages.push(("Upload", assets::CLOUD_UPLOAD, upload_tab(mtm, &controller)));
    }
    pages.push(("Shortcuts", assets::KEYBOARD, shortcuts_tab(mtm, &controller)));
    pages.push(("About", assets::INFO, about_tab(mtm, &controller)));
    // All tabs share the width of the widest one, each has its own height.
    let width = pages.iter().map(|(_, _, view)| view.frame().size.width).fold(0.0, f64::max);
    for (title, icon, view) in pages {
        let page = NSViewController::new(mtm);
        page.setView(&view);
        // Otherwise the window takes the default size and pushes the content to the bottom.
        page.setPreferredContentSize(NSSize::new(width, view.frame().size.height));
        page.setTitle(Some(&NSString::from_str(title)));
        let item = NSTabViewItem::tabViewItemWithViewController(&page);
        item.setImage(assets::icon(icon, 20.0).as_deref());
        tabs.addTabViewItem(&item);
    }
    if let Some(index) = tabs.tabViewItems().iter().position(|item| item.label().to_string() == last) {
        tabs.setSelectedTabViewItemIndex(index as isize);
    }

    let window = NSWindow::windowWithContentViewController(&tabs);
    window.setStyleMask(NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Resizable);
    if let Some(page) = tabs
        .tabViewItems()
        .iter()
        .nth(tabs.selectedTabViewItemIndex().max(0) as usize)
        .and_then(|item| item.viewController(mtm))
    {
        limit(&window, width, page.preferredContentSize().height);
    }
    window.setToolbarStyle(NSWindowToolbarStyle::Preference);
    window.setCollectionBehavior(NSWindowCollectionBehavior::FullScreenNone);
    // The window is reused on the next open, WINDOW holds it.
    unsafe { window.setReleasedWhenClosed(false) };
    window.center();
    window
}

/// The window stretches only in width, from `min_width` to [`MAX_WIDTH`]. The tab sets the height.
fn limit(window: &NSWindow, min_width: f64, height: f64) {
    window.setContentMinSize(NSSize::new(min_width, height));
    window.setContentMaxSize(NSSize::new(MAX_WIDTH, height));
}

/// Settings table row.
enum Row {
    Field(&'static str, Retained<NSView>),
    /// Row whose control stretches with the window.
    Wide(&'static str, Retained<NSView>),
    Note(Retained<NSView>),
    /// Row with a checkbox in place of the label.
    Check(Retained<NSView>, Retained<NSView>),
}

/// Launch, menu bar, links and updates.
fn general_tab(mtm: MainThreadMarker, controller: &Controller) -> Retained<NSView> {
    let current = Settings::load();
    let login = checkbox(mtm, "Launch at login", launches_at_login(), controller, sel!(toggleLaunchAtLogin:));
    let hide_icon = checkbox(mtm, "Hide the menu bar icon", current.hide_icon, controller, sel!(toggleHideIcon:));
    let hide_hint = label(mtm, "Open Kadro again from Applications to get back to Settings.");
    hide_hint.setTextColor(Some(&NSColor::secondaryLabelColor()));
    let updates_on =
        checkbox(mtm, "Check for updates once a day", current.check_updates, controller, sel!(toggleCheckUpdates:));
    let check_now = unsafe {
        NSButton::buttonWithTitle_target_action(
            ns_string!("Check Now"),
            Some(controller),
            Some(sel!(checkUpdatesNow:)),
            mtm,
        )
    };
    let upload_on = checkbox(mtm, "Upload to S3-compatible storage", current.upload, controller, sel!(toggleUpload:));
    let links_on =
        checkbox(mtm, "Follow kadro:// links from other apps", current.links_enabled, controller, sel!(toggleLinks:));
    let mcp_on = checkbox(mtm, "Enable MCP integration", current.mcp_enabled, controller, sel!(toggleMcp:));
    let main_rows = vec![
        Row::Field("Autostart", view(&login)),
        Row::Field("Menu bar", view(&hide_icon)),
        Row::Field("", view(&hide_hint)),
        Row::Field("Updates", inline(mtm, &[view(&updates_on), view(&check_now)])),
    ];
    let mut advanced_rows = vec![Row::Field("Upload", view(&upload_on)), Row::Field("Links", view(&links_on))];
    if current.links_enabled {
        advanced_rows
            .push(Row::Field("", inline(mtm, &radios(mtm, current.links, controller, sel!(changeLinkPolicy:)))));
    }
    advanced_rows.push(Row::Field("MCP", view(&mcp_on)));
    if current.mcp_enabled {
        let mcp_status = label(mtm, "");
        mcp_status.setFont(Some(&glass::tabular_font(12.0)));
        mcp_status.setLineBreakMode(NSLineBreakMode::ByTruncatingMiddle);
        let mcp_clients = label(mtm, "");
        mcp_clients.setFont(Some(&glass::tabular_font(11.5)));
        mcp_clients.setTextColor(Some(&NSColor::secondaryLabelColor()));
        mcp_clients.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        let copy_config = unsafe {
            NSButton::buttonWithTitle_target_action(
                ns_string!("Copy Configuration…"),
                Some(controller),
                Some(sel!(showMcpCopyMenu:)),
                mtm,
            )
        };
        let revoke = unsafe {
            NSButton::buttonWithTitle_target_action(
                ns_string!("Revoke Permissions"),
                Some(controller),
                Some(sel!(revokeMcpPermissions:)),
                mtm,
            )
        };
        let _ = controller.ivars().mcp_status.set(mcp_status.clone());
        let _ = controller.ivars().mcp_clients.set(mcp_clients.clone());
        let _ = controller.ivars().mcp_revoke.set(revoke.clone());
        controller.update_mcp_controls();
        advanced_rows.push(Row::Wide("Status", view(&mcp_status)));
        advanced_rows.push(Row::Wide("Clients", view(&mcp_clients)));
        advanced_rows.push(Row::Field("", inline(mtm, &[view(&copy_config), view(&revoke)])));
    }
    sections(mtm, &[("", &main_rows), ("Advanced", &advanced_rows)])
}

/// What happens after a screenshot, what gets in the frame, and scrolling capture.
fn capture_tab(mtm: MainThreadMarker, controller: &Controller) -> Retained<NSView> {
    let current = Settings::load();
    let after_capture = radios(mtm, current.after_capture, controller, sel!(changeAfterCapture:));
    if let Some(nothing) = after_capture.last().and_then(|v| v.clone().downcast::<NSButton>().ok()) {
        let _ = controller.ivars().show_nothing.set(nothing);
    }
    let copy = checkbox(mtm, "Copy", current.copy_to_clipboard, controller, sel!(toggleDestination:));
    let save = checkbox(mtm, "Save", current.save_to_file, controller, sel!(toggleDestination:));
    let hiding = radios(mtm, current.preview_hiding, controller, sel!(changePreviewHiding:));
    *controller.ivars().hide_preview.borrow_mut() = radio_buttons(&hiding);
    let confirmation = radios(mtm, current.confirmation, controller, sel!(changeConfirmation:));
    *controller.ivars().confirm_without_preview.borrow_mut() = radio_buttons(&confirmation);
    let _ = controller.ivars().copy.set(copy.clone());
    let _ = controller.ivars().save.set(save.clone());
    controller.update_destinations();

    let cursor = radios(mtm, current.cursor, controller, sel!(changeCursor:));
    let mut window_background = radios(mtm, current.window_background, controller, sel!(changeWindowBackground:));
    let window_color =
        NSColorWell::initWithFrame(NSColorWell::alloc(mtm), NSRect::new(NSPoint::ZERO, NSSize::new(38.0, 24.0)));
    window_color.setColorWellStyle(NSColorWellStyle::Minimal);
    let c = current.window_color;
    window_color.setColor(&NSColor::colorWithSRGBRed_green_blue_alpha(c.red, c.green, c.blue, 1.0));
    unsafe {
        window_color.setTarget(Some(controller));
        window_color.setAction(Some(sel!(changeWindowColor:)));
    }
    let _ = controller.ivars().window_color.set(window_color.clone());
    window_background.push(view(&window_color));

    let window_background_row = NSStackView::stackViewWithViews(&NSArray::from_retained_slice(&window_background), mtm);
    window_background_row.setSpacing(16.0);
    window_background_row.setDetachesHiddenViews(false);

    let scroll_limit = radios(mtm, current.scroll_limit, controller, sel!(changeScrollLimit:));
    let scroll_speed = radios(mtm, current.scroll_speed, controller, sel!(changeScrollSpeed:));
    let scroll_reverse = checkbox(
        mtm,
        "Reverse direction, for apps that scroll the other way",
        current.scroll_reverse,
        controller,
        sel!(toggleScrollReverse:),
    );
    controller.update_capture_controls();

    let after_rows = [
        Row::Field("Show", inline(mtm, &after_capture)),
        Row::Field("Screenshot goes to", inline(mtm, &[view(&copy), view(&save)])),
        Row::Field("Hide preview", inline(mtm, &hiding)),
        Row::Field("Confirm without preview", inline(mtm, &confirmation)),
    ];
    let image_rows =
        [Row::Field("Cursor", inline(mtm, &cursor)), Row::Field("Behind windows", view(&window_background_row))];
    let scroll_rows = [
        Row::Field("Capture up to", inline(mtm, &scroll_limit)),
        Row::Field("Scroll speed", inline(mtm, &scroll_speed)),
        Row::Field("", view(&scroll_reverse)),
    ];
    sections(mtm, &[("After capture", &after_rows), ("Image", &image_rows), ("Scrolling capture", &scroll_rows)])
}

/// Where and how screenshots are saved, the library and text recognition.
fn saving_tab(mtm: MainThreadMarker, controller: &Controller) -> Retained<NSView> {
    let current = Settings::load();

    let directory = unsafe {
        NSButton::buttonWithTitle_target_action(
            &NSString::from_str(&display_path(&current.directory.to_string_lossy())),
            Some(controller),
            Some(sel!(chooseDirectory:)),
            mtm,
        )
    };
    directory.setImage(assets::icon(assets::FOLDER_OPEN, 14.0).as_deref());
    directory.setImagePosition(NSCellImagePosition::ImageLeading);
    directory.setAlignment(NSTextAlignment::Left);
    directory.setLineBreakMode(NSLineBreakMode::ByTruncatingMiddle);
    directory.setFont(Some(&assets::font(FONT_SIZE)));
    directory.widthAnchor().constraintGreaterThanOrEqualToConstant(FIELD_WIDTH).setActive(true);
    let _ = controller.ivars().directory.set(directory.clone());

    let file_name = NSTextField::textFieldWithString(&NSString::from_str(&current.file_name_template), mtm);
    file_name.setPlaceholderString(Some(&NSString::from_str(DEFAULT_FILE_NAME_TEMPLATE)));
    file_name.setFont(Some(&assets::font(FONT_SIZE)));
    file_name.widthAnchor().constraintGreaterThanOrEqualToConstant(FIELD_WIDTH).setActive(true);
    // The delegate is not retained by the field, the controller lives in CONTROLLER.
    unsafe { file_name.setDelegate(Some(ProtocolObject::from_ref(controller))) };
    let tokens = label(mtm, "Tokens: {date} {time} {mode} {app}");
    tokens.setFont(Some(&assets::font(11.5)));
    tokens.setTextColor(Some(&NSColor::secondaryLabelColor()));
    let preview = label(mtm, "");
    preview.setFont(Some(&glass::tabular_font(11.5)));
    preview.setTextColor(Some(&NSColor::secondaryLabelColor()));
    preview.setLineBreakMode(NSLineBreakMode::ByTruncatingMiddle);
    let _ = controller.ivars().file_name_preview.set(preview.clone());
    controller.update_file_name_preview();
    let formats = radios(mtm, current.format, controller, sel!(changeFormat:));
    let downscale =
        checkbox(mtm, "Downscale to 1× when saving", current.downscale_retina, controller, sel!(toggleDownscale:));

    let library_on =
        checkbox(mtm, "Keep a library of saved screenshots", current.library, controller, sel!(toggleLibrary:));
    let library_limit = radios(mtm, current.library_limit, controller, sel!(changeLibraryLimit:));
    *controller.ivars().library_limit.borrow_mut() = radio_buttons(&library_limit);
    let clear_library = unsafe {
        NSButton::buttonWithTitle_target_action(
            ns_string!("Clear Library Data…"),
            Some(controller),
            Some(sel!(clearLibrary:)),
            mtm,
        )
    };
    let _ = controller.ivars().clear_library.set(clear_library.clone());
    controller.update_saving_controls();

    let language = recognition_languages(mtm, current.recognition_language.as_deref(), controller);
    let single_line = checkbox(mtm, "Join lines into one", current.single_line, controller, sel!(toggleSingleLine:));

    let files_rows = [
        Row::Wide("Screenshots folder", view(&directory)),
        Row::Wide("File name", view(&file_name)),
        Row::Field("", view(&tokens)),
        Row::Wide("", view(&preview)),
        Row::Field("Format", inline(mtm, &formats)),
        Row::Field("Retina screenshots", view(&downscale)),
    ];
    let library_rows = [
        Row::Field("", view(&library_on)),
        Row::Field("Remember up to", inline(mtm, &library_limit)),
        Row::Field("", view(&clear_library)),
    ];
    let ocr_rows = [Row::Wide("Language", view(&language)), Row::Field("", view(&single_line))];
    sections(mtm, &[("Files", &files_rows), ("Library", &library_rows), ("Text recognition", &ocr_rows)])
}

fn editor_tab(mtm: MainThreadMarker, controller: &Controller) -> Retained<NSView> {
    let current = Settings::load();
    let esc = radios(mtm, current.esc_action, controller, sel!(changeEscAction:));
    let zoom = radios(mtm, current.default_zoom, controller, sel!(changeDefaultZoom:));
    let on_top = checkbox(
        mtm,
        "Keep the editor above other windows",
        current.editor_on_top,
        controller,
        sel!(toggleEditorOnTop:),
    );
    let scroll = checkbox(mtm, "Zoom with the scroll wheel", current.scroll_zoom, controller, sel!(toggleScrollZoom:));
    let scroll_hint = label(mtm, "Otherwise hold ⌘ while scrolling, or pinch.");
    scroll_hint.setFont(Some(&assets::font(11.5)));
    scroll_hint.setTextColor(Some(&NSColor::secondaryLabelColor()));
    let rows = [
        Row::Field("Esc in the editor", inline(mtm, &esc)),
        Row::Field("Open screenshots", inline(mtm, &zoom)),
        Row::Field("Window", view(&on_top)),
        Row::Field("Zoom", view(&scroll)),
        Row::Field("", view(&scroll_hint)),
    ];
    sections(mtm, &[("", &rows)])
}

/// Upload storage: endpoint, bucket, keys, link style and the connection check.
fn upload_tab(mtm: MainThreadMarker, controller: &Controller) -> Retained<NSView> {
    let current = upload::Storage::load();
    let field = |value: &str, placeholder: &str, id: &str, secure: bool| -> Retained<NSTextField> {
        let field: Retained<NSTextField> = if secure {
            let secure: Retained<NSSecureTextField> =
                unsafe { msg_send![NSSecureTextField::alloc(mtm), initWithFrame: NSRect::ZERO] };
            secure.setStringValue(&NSString::from_str(value));
            Retained::into_super(secure)
        } else {
            NSTextField::textFieldWithString(&NSString::from_str(value), mtm)
        };
        field.setPlaceholderString(Some(&NSString::from_str(placeholder)));
        field.setFont(Some(&assets::font(FONT_SIZE)));
        field.setIdentifier(Some(&NSString::from_str(id)));
        field.widthAnchor().constraintGreaterThanOrEqualToConstant(FIELD_WIDTH * 1.5).setActive(true);
        // The delegate is not retained by the field, the controller lives in CONTROLLER.
        unsafe { field.setDelegate(Some(ProtocolObject::from_ref(controller))) };
        field
    };
    let text = |key: &str| settings::string(key).unwrap_or_default();
    let endpoint = field(
        &text(settings::UPLOAD_ENDPOINT),
        "Empty for Amazon S3, or https://… for R2, B2 and others",
        settings::UPLOAD_ENDPOINT,
        false,
    );
    let region = field(&text(settings::UPLOAD_REGION), "us-east-1, or auto for R2", settings::UPLOAD_REGION, false);
    let bucket = field(&text(settings::UPLOAD_BUCKET), "my-screenshots", settings::UPLOAD_BUCKET, false);
    let prefix =
        field(&text(settings::UPLOAD_PREFIX), "Folder inside the bucket, optional", settings::UPLOAD_PREFIX, false);
    let access = field(&current.access_key, "Stored in the Keychain", upload::ACCESS_KEY, false);
    let secret = field(&current.secret_key, "Stored in the Keychain", upload::SECRET_KEY, true);
    let links = radios(mtm, current.links, controller, sel!(changeLinkKind:));
    let expiry = radios(mtm, current.expiry, controller, sel!(changeLinkExpiry:));
    *controller.ivars().link_expiry.borrow_mut() = radio_buttons(&expiry);
    let public_url = field(
        &text(settings::UPLOAD_PUBLIC_URL),
        "https://img.example.com, optional",
        settings::UPLOAD_PUBLIC_URL,
        false,
    );
    let _ = controller.ivars().public_url.set(public_url.clone());
    let test = unsafe {
        NSButton::buttonWithTitle_target_action(
            ns_string!("Test Connection"),
            Some(controller),
            Some(sel!(testUpload:)),
            mtm,
        )
    };
    let _ = controller.ivars().test_button.set(test.clone());
    let status = label(mtm, "");
    status.setTextColor(Some(&NSColor::secondaryLabelColor()));
    status.setLineBreakMode(NSLineBreakMode::ByWordWrapping);
    status.setPreferredMaxLayoutWidth(FIELD_WIDTH);
    let _ = controller.ivars().test_status.set(status.clone());
    controller.update_upload_controls();

    let storage_rows = [
        Row::Wide("Endpoint", view(&endpoint)),
        Row::Wide("Region", view(&region)),
        Row::Wide("Bucket", view(&bucket)),
        Row::Wide("Path prefix", view(&prefix)),
    ];
    let key_rows = [
        Row::Wide("Access key", view(&access)),
        Row::Wide("Secret key", view(&secret)),
        Row::Field("", inline(mtm, &[view(&test), view(&status)])),
    ];
    let link_rows = [
        Row::Field("Copy after upload", inline(mtm, &links)),
        Row::Field("Temporary links last", inline(mtm, &expiry)),
        Row::Wide("Public address", view(&public_url)),
    ];
    sections(mtm, &[("Storage", &storage_rows), ("Keys", &key_rows), ("Links", &link_rows)])
}

fn shortcuts_tab(mtm: MainThreadMarker, controller: &Controller) -> Retained<NSView> {
    let how = label(
        mtm,
        "Unchecked actions leave the menu and their shortcuts stop working.\nTo use ⇧⌘3 and ⇧⌘4, turn them off in Keyboard Shortcuts → Screenshots.",
    );
    how.setTextColor(Some(&NSColor::secondaryLabelColor()));
    let open_settings = unsafe {
        NSButton::buttonWithTitle_target_action(
            ns_string!("Open Keyboard Settings"),
            Some(controller),
            Some(sel!(openKeyboardSettings:)),
            mtm,
        )
    };
    open_settings.setFont(Some(&assets::font(FONT_SIZE)));

    let message = label(mtm, "");
    let upload = settings::upload_enabled();
    // The checkbox on the left hides the action from the menu and turns its shortcut off.
    let shortcut = |action: &Action| {
        let button = ShortcutButton::new(mtm, *action, &message);
        button.widthAnchor().constraintEqualToConstant(SHORTCUT_WIDTH).setActive(true);
        button.setEnabled(action.is_enabled());
        controller.ivars().shortcuts.borrow_mut().push(button.clone());
        let check = checkbox(mtm, action.title(), action.is_enabled(), controller, sel!(toggleAction:));
        check.setTag(action.index() as isize);
        Row::Check(view(&check), view(&button))
    };
    let group_card = |title: &str, actions: &[Action]| -> Retained<NSView> {
        let shown = actions.iter().filter(|a| upload || **a != Action::UploadLast);
        let rows: Vec<_> = shown.map(&shortcut).collect();
        let grid = table(mtm, &rows, None);
        let card = glass::card(mtm, &grid, 14.0);
        let heading = label(mtm, title);
        heading.setFont(Some(&assets::semibold_font(FONT_SIZE)));
        let stack = NSStackView::stackViewWithViews(&NSArray::from_retained_slice(&[view(&heading), view(&card)]), mtm);
        stack.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
        stack.setAlignment(NSLayoutAttribute::Leading);
        stack.setSpacing(6.0);
        view(&stack)
    };
    // The first seven actions capture the screen, the rest work with finished screenshots.
    let (capture, screenshots) = Action::ALL.split_at(7);
    let columns = side_by_side(mtm, &group_card("Capture", capture), &group_card("Screenshots", screenshots));
    let rows = grid(
        mtm,
        &[Row::Note(view(&how)), Row::Note(view(&open_settings)), Row::Note(columns), Row::Note(view(&message))],
    );
    ShortcutButton::show(&message, "");
    rows
}

/// Version, author, license and repository link.
fn about_tab(mtm: MainThreadMarker, controller: &Controller) -> Retained<NSView> {
    let icon = NSImageView::new(mtm);
    icon.setImage(NSApplication::sharedApplication(mtm).applicationIconImage().as_deref());
    icon.widthAnchor().constraintEqualToConstant(96.0).setActive(true);
    icon.heightAnchor().constraintEqualToConstant(96.0).setActive(true);
    let name = label(mtm, "Kadro");
    name.setFont(Some(&assets::semibold_font(22.0)));
    let version = label(mtm, &format!("Version {}", env!("CARGO_PKG_VERSION")));
    version.setFont(Some(&glass::tabular_font(12.5)));
    version.setTextColor(Some(&NSColor::secondaryLabelColor()));
    let summary = label(mtm, "Capture, annotate, recognize and share screenshots from the menu bar.");
    let author = label(mtm, "Made by Binido");
    let link = |title: &str, address: &str| {
        let button = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str(title),
                Some(controller),
                Some(sel!(openLink:)),
                mtm,
            )
        };
        button.setBordered(false);
        // Otherwise the first link gets focus when the tab opens and is outlined with a ring.
        button.setRefusesFirstResponder(true);
        button.setFont(Some(&assets::font(FONT_SIZE)));
        button.setContentTintColor(Some(&NSColor::linkColor()));
        button.setIdentifier(Some(&NSString::from_str(address)));
        view(&button)
    };
    let repository = link("github.com/binido/Kadro", REPOSITORY_URL);
    let credits = label(mtm, "Space Grotesk font under the SIL Open Font License, Lucide icons under the ISC License.");
    credits.setTextColor(Some(&NSColor::secondaryLabelColor()));
    credits.setFont(Some(&assets::font(11.0)));

    let stack = NSStackView::stackViewWithViews(
        &NSArray::from_retained_slice(&[
            view(&icon),
            view(&name),
            view(&version),
            view(&summary),
            view(&author),
            link("MIT License", LICENSE_URL),
            repository.clone(),
            view(&credits),
        ]),
        mtm,
    );
    stack.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
    stack.setAlignment(NSLayoutAttribute::CenterX);
    stack.setSpacing(6.0);
    stack.setCustomSpacing_afterView(12.0, &icon);
    stack.setCustomSpacing_afterView(16.0, &version);
    stack.setCustomSpacing_afterView(16.0, &summary);
    stack.setCustomSpacing_afterView(16.0, &repository);

    let size = stack.fittingSize();
    let container = NSView::initWithFrame(
        NSView::alloc(mtm),
        NSRect::new(NSPoint::ZERO, NSSize::new(size.width + 2.0 * MARGIN, size.height + 2.0 * MARGIN)),
    );
    stack.setTranslatesAutoresizingMaskIntoConstraints(false);
    container.addSubview(&stack);
    // The block is centered in the window at any width.
    stack.centerXAnchor().constraintEqualToAnchor(&container.centerXAnchor()).setActive(true);
    stack.topAnchor().constraintEqualToAnchor_constant(&container.topAnchor(), MARGIN).setActive(true);
    container
}

/// Grouped section cards sharing one aligned label column across the tab.
fn sections(mtm: MainThreadMarker, groups: &[(&str, &[Row])]) -> Retained<NSView> {
    let shared_label_width = groups
        .iter()
        .flat_map(|(_, rows)| rows.iter())
        .filter_map(|row| match row {
            Row::Field(title, _) | Row::Wide(title, _) if !title.is_empty() => {
                Some(label(mtm, title).fittingSize().width)
            }
            _ => None,
        })
        .fold(0.0_f64, f64::max);
    let label_width = (shared_label_width > 0.0).then_some(shared_label_width);

    let stack = NSStackView::new(mtm);
    stack.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
    stack.setAlignment(NSLayoutAttribute::Leading);
    stack.setSpacing(14.0);
    for (title, rows) in groups {
        let grid = table(mtm, rows, label_width);
        let card = glass::card(mtm, &grid, 14.0);
        if title.is_empty() {
            stack.addArrangedSubview(&card);
            card.widthAnchor().constraintEqualToAnchor(&stack.widthAnchor()).setActive(true);
        } else {
            let heading = label(mtm, title);
            heading.setFont(Some(&assets::semibold_font(FONT_SIZE)));
            let block =
                NSStackView::stackViewWithViews(&NSArray::from_retained_slice(&[view(&heading), view(&card)]), mtm);
            block.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
            block.setAlignment(NSLayoutAttribute::Leading);
            block.setSpacing(6.0);
            stack.addArrangedSubview(&block);
            block.widthAnchor().constraintEqualToAnchor(&stack.widthAnchor()).setActive(true);
            card.widthAnchor().constraintEqualToAnchor(&block.widthAnchor()).setActive(true);
        }
    }
    let size = stack.fittingSize();
    let container = NSView::initWithFrame(
        NSView::alloc(mtm),
        NSRect::new(NSPoint::ZERO, NSSize::new(size.width + 2.0 * MARGIN, size.height + 2.0 * MARGIN)),
    );
    stack.setTranslatesAutoresizingMaskIntoConstraints(false);
    container.addSubview(&stack);
    stack.leadingAnchor().constraintEqualToAnchor_constant(&container.leadingAnchor(), MARGIN).setActive(true);
    stack.trailingAnchor().constraintEqualToAnchor_constant(&container.trailingAnchor(), -MARGIN).setActive(true);
    stack.topAnchor().constraintEqualToAnchor_constant(&container.topAnchor(), MARGIN).setActive(true);
    container
        .bottomAnchor()
        .constraintGreaterThanOrEqualToAnchor_constant(&stack.bottomAnchor(), MARGIN)
        .setActive(true);
    container
}

/// Settings table with padding to the window edges.
fn grid(mtm: MainThreadMarker, rows: &[Row]) -> Retained<NSView> {
    let grid = table(mtm, rows, None);
    let size = grid.fittingSize();
    let container = NSView::initWithFrame(
        NSView::alloc(mtm),
        NSRect::new(NSPoint::ZERO, NSSize::new(size.width + 2.0 * MARGIN, size.height + 2.0 * MARGIN)),
    );
    grid.setTranslatesAutoresizingMaskIntoConstraints(false);
    container.addSubview(&grid);
    // The table is pinned to the top and stretches in width with the window.
    grid.leadingAnchor().constraintEqualToAnchor_constant(&container.leadingAnchor(), MARGIN).setActive(true);
    grid.trailingAnchor().constraintEqualToAnchor_constant(&container.trailingAnchor(), -MARGIN).setActive(true);
    grid.topAnchor().constraintEqualToAnchor_constant(&container.topAnchor(), MARGIN).setActive(true);
    container
        .bottomAnchor()
        .constraintGreaterThanOrEqualToAnchor_constant(&grid.bottomAnchor(), MARGIN)
        .setActive(true);
    container
}

/// Two views side by side, aligned to the top.
fn side_by_side(mtm: MainThreadMarker, left: &NSView, right: &NSView) -> Retained<NSView> {
    const GAP: f64 = 16.0;
    let (l, r) = (left.fittingSize(), right.fittingSize());
    let size = NSSize::new(l.width + GAP + r.width, l.height.max(r.height));
    // Frames are set by hand. In a stack the short table stretches to the height of the long one and spreads its rows.
    let pair = NSView::initWithFrame(NSView::alloc(mtm), NSRect::new(NSPoint::ZERO, size));
    left.setFrame(NSRect::new(NSPoint::new(0.0, size.height - l.height), l));
    right.setFrame(NSRect::new(NSPoint::new(l.width + GAP, size.height - r.height), r));
    pair.addSubview(left);
    pair.addSubview(right);
    pair.widthAnchor().constraintEqualToConstant(size.width).setActive(true);
    pair.heightAnchor().constraintEqualToConstant(size.height).setActive(true);
    pair
}

/// Right-aligned labels for controls, headings and full-width notes.
fn table(mtm: MainThreadMarker, rows: &[Row], fixed_label_width: Option<f64>) -> Retained<NSGridView> {
    let mut label_width: f64 = fixed_label_width.unwrap_or(0.0);
    let cells: Vec<_> = rows
        .iter()
        .map(|row| {
            let empty = NSGridCell::emptyContentView(mtm);
            let pair = match row {
                Row::Field(title, control) | Row::Wide(title, control) => {
                    let title = label(mtm, title);
                    label_width = label_width.max(title.fittingSize().width);
                    [view(&title), control.clone()]
                }
                Row::Note(note) => [note.clone(), empty],
                Row::Check(check, control) => {
                    label_width = label_width.max(check.fittingSize().width);
                    [check.clone(), control.clone()]
                }
            };
            NSArray::from_retained_slice(&pair)
        })
        .collect();
    let grid = NSGridView::gridViewWithViews(&NSArray::from_retained_slice(&cells), mtm);
    // Otherwise the extra window width goes to the labels instead of the controls. A table of notes only
    // has no labels, and a zero column squeezes the window.
    if label_width > 0.0 {
        grid.columnAtIndex(0).setWidth(label_width);
    }
    grid.setRowSpacing(10.0);
    grid.setColumnSpacing(12.0);
    grid.setYPlacement(NSGridCellPlacement::Center);
    grid.columnAtIndex(0).setXPlacement(NSGridCellPlacement::Trailing);
    for (index, row) in rows.iter().enumerate() {
        match row {
            Row::Field(..) => continue,
            Row::Check(..) => {
                grid.cellAtColumnIndex_rowIndex(0, index as isize).setXPlacement(NSGridCellPlacement::Leading);
                continue;
            }
            Row::Wide(..) => {
                grid.cellAtColumnIndex_rowIndex(1, index as isize).setXPlacement(NSGridCellPlacement::Fill);
                continue;
            }
            Row::Note(_) => {}
        }
        grid.mergeCellsInHorizontalRange_verticalRange(NSRange::new(0, 2), NSRange::new(index, 1));
        grid.cellAtColumnIndex_rowIndex(0, index as isize).setXPlacement(NSGridCellPlacement::Leading);
    }

    grid
}

fn radio_buttons(views: &[Retained<NSView>]) -> Vec<Retained<NSButton>> {
    views.iter().filter_map(|v| v.clone().downcast::<NSButton>().ok()).collect()
}

/// Controls in one row, like Copy and Save.
fn inline(mtm: MainThreadMarker, views: &[Retained<NSView>]) -> Retained<NSView> {
    let stack = NSStackView::stackViewWithViews(&NSArray::from_retained_slice(views), mtm);
    stack.setSpacing(16.0);
    view(&stack)
}

fn label(mtm: MainThreadMarker, text: &str) -> Retained<NSTextField> {
    let label = NSTextField::labelWithString(&NSString::from_str(text), mtm);
    label.setFont(Some(&assets::font(FONT_SIZE)));
    label
}

fn checkbox(mtm: MainThreadMarker, title: &str, on: bool, target: &Controller, action: Sel) -> Retained<NSButton> {
    let button = unsafe {
        NSButton::checkboxWithTitle_target_action(&NSString::from_str(title), Some(target), Some(action), mtm)
    };
    button.setState(state(on));
    button.setFont(Some(&assets::font(FONT_SIZE)));
    button
}

/// Radio buttons for every variant of a setting in one row. Each tag is its index in [`Choice::ALL`].
fn radios<T: Choice>(mtm: MainThreadMarker, selected: T, target: &Controller, action: Sel) -> Vec<Retained<NSView>> {
    T::ALL
        .iter()
        .enumerate()
        .map(|(index, choice)| {
            // AppKit groups radio buttons with a shared action and a shared parent on its own.
            let radio = unsafe {
                NSButton::radioButtonWithTitle_target_action(
                    &NSString::from_str(choice.title()),
                    Some(target),
                    Some(action),
                    mtm,
                )
            };
            radio.setTag(index as isize);
            radio.setState(state(*choice == selected));
            radio.setFont(Some(&assets::font(FONT_SIZE)));
            view(&radio)
        })
        .collect()
}

/// Saves the setting variant chosen with a radio button from [`radios`].
fn store_choice<T: Choice>(radio: &NSButton) {
    if let Some(choice) = usize::try_from(radio.tag()).ok().and_then(|index| T::ALL.get(index)) {
        settings::set_choice(*choice);
    }
}

fn view(view: &NSView) -> Retained<NSView> {
    view.retain()
}

/// After the screenshot folder changes, offers to add its screenshots to the library.
fn offer_reindex(mtm: MainThreadMarker, directory: std::path::PathBuf) {
    if !Settings::load().library {
        return;
    }
    let alert = NSAlert::new(mtm);
    alert.setMessageText(ns_string!("Add screenshots from the new folder to the library?"));
    alert.setInformativeText(ns_string!(
        "Kadro will index the images there and recognize their text in the background."
    ));
    alert.addButtonWithTitle(ns_string!("Add"));
    alert.addButtonWithTitle(ns_string!("Not Now"));
    if alert.runModal() == NSAlertFirstButtonReturn {
        output::in_background(move || library::import(&directory));
    }
}

/// Recognition language picker: system languages or one of the Vision languages with its English name.
fn recognition_languages(
    mtm: MainThreadMarker,
    selected: Option<&str>,
    target: &Controller,
) -> Retained<NSPopUpButton> {
    let popup = NSPopUpButton::initWithFrame_pullsDown(NSPopUpButton::alloc(mtm), NSRect::ZERO, false);
    let english = NSLocale::localeWithLocaleIdentifier(ns_string!("en"));
    let languages = recognize::languages();
    let titles = std::iter::once("System languages".to_string()).chain(languages.iter().map(|code| {
        let name = english.localizedStringForLocaleIdentifier(&NSString::from_str(code)).to_string();
        format!("{name} ({code})")
    }));
    for title in titles {
        popup.addItemWithTitle(&NSString::from_str(&title));
    }
    let index = selected.and_then(|code| languages.iter().position(|l| l == code)).map_or(0, |i| i + 1);
    popup.selectItemAtIndex(index as isize);
    popup.setFont(Some(&assets::font(FONT_SIZE)));
    unsafe {
        popup.setTarget(Some(target));
        popup.setAction(Some(sel!(changeRecognitionLanguage:)));
    }
    popup
}

fn is_on(button: &NSButton) -> bool {
    button.state() == NSControlStateValueOn
}

fn state(on: bool) -> isize {
    if on { NSControlStateValueOn } else { NSControlStateValueOff }
}

/// Launch at login works only for an app bundled as .app and placed in Applications.
fn launches_at_login() -> bool {
    let status = unsafe { SMAppService::mainAppService().status() };
    status == SMAppServiceStatus::Enabled
}

/// Path for the button label, the home folder is shortened to `~`.
fn display_path(path: &str) -> String {
    let home = std::env::var("HOME").ok();
    match home.as_deref().and_then(|home| path.strip_prefix(home)) {
        Some(rest) => format!("~{rest}"),
        None => path.to_string(),
    }
}
