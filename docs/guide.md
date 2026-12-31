# Kadro user guide

[Install Kadro](../README.md#install) · [MCP setup](mcp.md) · [Build from source](../CONTRIBUTING.md)

Open Kadro from Applications and look for its icon in the menu bar. Launching it again opens
Settings. The menu lists the shortcuts currently assigned on your Mac.

## Take a screenshot

| Action | Default shortcut | What to do |
| --- | --- | --- |
| Capture Full Screen | ⌃⇧1 | Move the pointer to the display you want. |
| Capture Region | ⌃⇧2 | Drag a rectangle. The magnifier and pixel dimensions help you line up the edges. |
| Capture Window | ⌃⇧3 | Point at a window and click. |

⌃ means Control and ⇧ means Shift. While dragging a region, use the arrow keys to move the
corner by one point, or Shift and an arrow for ten. Hold Shift while dragging to make a square.

Under **More**, choose **Repeat Last Region** for a series of shots of the same area,
**Capture Active Window** to skip the picker, or **Capture Full Screen in 3 s** to give
yourself time to open a menu. The countdown appears in the menu bar.

In **Settings → Capture**, choose **No shadow** for squared window corners or **Transparent**
to keep the shadow. **Cursor → Auto** includes the pointer in full-screen shots. Choose
**Show** or **Hide** to override it.

### Capture a scrolling page

1. Choose **Scrolling Capture** and drag over the scrollable area.
2. Scroll manually or let Kadro scroll up or down. Automatic scrolling needs macOS
   Accessibility access. Manual scrolling works without it.
3. Press Return to finish early or Esc to cancel. Kadro also stops at the end of the page
   or at the height limit. It stitches overlapping frames and keeps fixed headers and footers once.

If a long page ends too soon, increase **Settings → Capture → Capture up to**. The default
limit is 20,000 pixels. The same section controls speed and direction for apps that scroll in reverse.

## Choose what happens after capture

By default, Kadro copies the image, saves a PNG to the Desktop and shows a preview.
In **Settings → Capture**, choose what to show independently of **Copy** and **Save**.

- **Preview** shows a thumbnail on the captured display. Hover for Edit, Copy, Save,
  Recognize Text, Pin and Close. Drag the thumbnail into another app to drop a file.
- **Editor** opens the screenshot for markup immediately.
- **Nothing** skips both windows. Keep Copy or Save enabled. The confirmation pop-up is optional.

Set **Hide preview** to **Manually** to keep the thumbnail visible. If a preview expires or
another capture replaces it before you copy, save or drag it, Kadro copies the image to the
clipboard. **Close** dismisses the preview without that fallback.

### Save files

In **Settings → Saving**, choose the screenshots folder, PNG, JPEG or HEIC, and whether to
downscale Retina images to 1× when saving. The default name is `Kadro {date} at {time}`.
Add `{mode}` for the capture type or `{app}` for the application. Check the preview below
the template before taking another shot.

## Edit and annotate

Click **Edit** on the preview or choose **More → Edit Last Screenshot**. To work on another
image, use **More → Open File…** or **Open from Clipboard**. Finder can open PNG, JPEG,
HEIC and GIF files with Kadro.

> [!WARNING]
> With **Save** enabled, the original is saved before editing. **Copy** can also put the original
> on the clipboard. Cover secrets with **Pixelate → Solid** or a filled rectangle. Blur and
> ordinary pixelation can leave text recoverable. Check the exported image before sharing.

| Task | Keys and controls |
| --- | --- |
| Select and adjust | **V** selects. Drag the body to move or the handles to reshape. Delete removes the selection. |
| Point to a detail | **A** arrow, **L** line, **R** rectangle, **O** oval |
| Draw or highlight | **P** pen, **H** highlighter |
| Label steps | **T** text, **N** counter. Double-click text to edit it. Counters renumber after deletion. |
| Obscure or emphasise | **B** blur, **X** pixelate, **S** spotlight, **M** magnifier (2×, 3× or 4×) |
| Measure | **U** ruler. Drag a distance or click a plain area to measure its edges in pixels or points. |
| Copy a colour | **I** Color Picker. Click to copy HEX, RGB or HSL in sRGB. |
| Crop or resize | **C**, drag, then Return to apply the crop. **Resize** keeps the aspect ratio. |
| Undo or redo | ⌘Z or ⇧⌘Z |

Use the toolbar to change colour, size and style for the selection or the next mark. For example,
choose an open or double arrowhead, a dashed line, a rounded rectangle or a text background.
Annotations snap to edges and centres as you move them.

- **Add Capture** places another region on the canvas. Drag it to move or resize it.
- **Backdrop** adds a gradient, mesh, solid colour or blurred copy of the image. Adjust padding,
  shadow, inner and outer corners, inset and aspect ratio. **Trim plain edges** removes uniform
  margins. Use **Randomize** or **Reverse** to change the gradient.
- **Zoom** with a pinch, ⌘ and the scroll wheel, or ⌘+ and ⌘−. Press ⌘9 to fit or ⌘0 for
  one image pixel per screen pixel. **Settings → Editor** controls initial zoom, plain wheel
  zoom and whether the window stays above other apps.

Press **⌘C** to copy, **⌘S** to save to the screenshots folder or **⇧⌘S** for Save As.
The file extension selects the format in Save As. Esc copies and closes by default.
Change it to **Save and close** or **Just close** in **Settings → Editor**.

## Copy text or read a code

Choose **Recognize Text** and drag over the text to copy it without saving an image.
Use the same action in the preview or editor to scan the entire screenshot. Kadro also reads
QR codes and barcodes. It offers to open or copy links and copies other values.

Apple Vision runs locally. In **Settings → Saving → Text recognition**, choose a language
or use the system default. Enable single-line output to join lines when pasting.

## Find a saved screenshot

Open **Library** to import existing screenshots from the configured folder on first use.
Choose a list or one of three tile sizes. Search by name, date or recognised text.
Text search becomes available as background recognition finishes.

Double-click a result or press Return to edit it. Right-click for Copy, Show in Finder or
Move to Trash. In **Settings → Saving → Library**, turn indexing on or off or change how
many screenshots Kadro remembers. The default limit is 5,000.

The local index stores recognised text in plain text under Application Support.
**Clear Library Data…** removes the index and thumbnails. Your screenshot files stay in place.

## Pin a reference

Use **Pin** on the preview or **More → Pin Last Screenshot**. A pin starts at the capture
position at 100% and floats above windows across Spaces, including full-screen apps.
Drag to move it. Right-click to copy, switch between 50%, 100% and 200%, make it
semi-transparent or close it. ⌘C copies the pin. Esc or a double-click closes it.

## Customise Kadro

- **Settings → Shortcuts** lets you record a shortcut for any listed action. Click its shortcut
  and press the new keys. Delete clears the binding and Esc cancels recording. Unchecking the
  action also hides it from the menu. If an action is missing, check this tab first.
- **Settings → General** controls launch at login. Install Kadro in Applications first.
  Under **Advanced**, you can enable [MCP integration](mcp.md) and revoke client permissions.
- **Settings → About** shows the version, author, licence and repository link.
