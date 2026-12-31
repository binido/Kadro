<div align="center">

<img src="assets/app-icon.svg" width="112" height="112" alt="Kadro icon">
<h1>Kadro</h1>
<p>A free, open-source screenshot app for macOS.<br>
Capture a window, mark up a detail, or copy text from the screen.</p>
<p>
<a href="https://github.com/binido/Kadro/releases/latest"><img src="https://img.shields.io/github/v/release/binido/Kadro?label=release&amp;color=5865d8" alt="Latest release"></a>
<img src="https://img.shields.io/badge/macOS-14%2B-333333?logo=apple&amp;logoColor=white" alt="macOS 14 or later">
<img src="https://img.shields.io/badge/download-Apple%20Silicon-333333" alt="Downloads for Apple Silicon">
<a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-333333" alt="MIT license"></a>
</p>
<p>
<a href="https://github.com/binido/Kadro/releases/latest"><b>Download for Mac</b></a> ·
<a href="#install">Install</a> · <a href="#features">Features</a> ·
<a href="docs/guide.md">User guide</a> · <a href="docs/mcp.md">MCP server</a> · <a href="CONTRIBUTING.md">Contribute</a>
</p>
<img src="docs/images/hero.png" width="900" alt="Kadro's native editor annotating capture settings with an arrow, rectangle and gradient backdrop">
<p><sub>Kadro’s editor highlighting the settings that copy and save a screenshot in one step.</sub></p>
</div>

## Install

**Requires macOS 14 or later. Release downloads are for Apple Silicon (M-series Macs).**
Kadro is under active development. The [roadmap](ROADMAP.md) tracks the path to 1.0.

1. Download the `.dmg` from the [latest release](https://github.com/binido/Kadro/releases/latest).
2. Open it and drag **Kadro** into **Applications**.
3. Open Kadro. Its icon appears in the menu bar.
4. Allow **Screen Recording** in **System Settings → Privacy & Security** when prompted.
   macOS may call this **Screen & System Audio Recording**. Relaunch Kadro if requested.

> [!NOTE]
> Current release builds are signed ad hoc and are not notarized by Apple. macOS may block the
> first launch. If you trust the download from this repository, use **System Settings → Privacy
> & Security → Open Anyway** after attempting to open it. You can also [build from source](#build-from-source).
> [Apple’s instructions](https://support.apple.com/en-us/102445).

Automatic scrolling additionally needs **Accessibility** access. Manual scrolling does not.
If a capture shortcut conflicts with macOS, choose another in **Settings → Shortcuts**, or disable
the corresponding system shortcut in **Keyboard → Keyboard Shortcuts → Screenshots**.

### Take your first screenshot

Press **Control + Shift + 2** and drag across the screen. By default, Kadro copies the image,
saves a PNG to your Desktop and shows a preview. Hover over the preview and click **Edit**.
Press **A** and drag to draw an arrow, then **⌘C** to copy the marked-up image.

Use **Control + Shift + 1** for the full screen or **Control + Shift + 3** for a window.
The [user guide](docs/guide.md) covers scrolling capture, keyboard controls and saving.

## Features

| Capture the right thing | Explain it clearly | Keep it useful |
| --- | --- | --- |
| Region, window, full screen, repeat and delayed capture | Arrows, shapes, text, counters and highlighting | Offline text, QR and barcode recognition |
| Scrolling capture, with automatic or manual scrolling | Blur, pixelate, spotlight and magnifier | Searchable screenshot library and floating pins |
| Retina and multiple displays | Crop, resize, measure, pick colours and add a backdrop | Clipboard and PNG/JPEG/HEIC files |

### Annotate a capture

Add an arrow, frame a detail or hide a distracting area. Annotations stay editable, and undo lets
you revisit your edits. Use the ruler for pixel measurements, the colour picker for HEX/RGB/HSL,
or Add Capture to combine another region with your image.

<img src="docs/images/editor.png" width="900" alt="Kadro editor with an arrow and rectangle highlighting Copy and Save in a cropped settings screenshot">

### Add a backdrop

Choose a gradient, mesh gradient, solid colour or blurred copy of the screenshot.
Adjust padding, shadows, corners and aspect ratio inside the editor.

<img src="docs/images/backdrop.png" width="900" alt="Backdrop controls for background, padding, shadow, corners and aspect ratio">

### Choose what happens after capture

Open every shot in the editor or keep a small preview in the corner. Set your own shortcuts
for frequent actions. Pin a screenshot above other windows when you need a reference. Find a saved image by
name, date or the text inside it in the Library.

<table>
<tr>
<td width="50%"><img src="docs/images/capture-settings.png" alt="Capture settings for preview, clipboard, saving, cursor and scrolling"><br><sub>Choose what happens after a capture.</sub></td>
<td width="50%"><img src="docs/images/shortcuts.png" alt="Configurable shortcuts for capture, OCR, editor, library and pinned screenshots"><br><sub>Record shortcuts for the actions you use.</sub></td>
</tr>
</table>

See the [user guide](docs/guide.md) for tools and settings, or the
[MCP server guide](docs/mcp.md) to connect Codex, Claude Code, or OpenCode through the optional
`kadro-mcp` adapter.

## Privacy

Capture, editing and Apple Vision text recognition run locally, and `Kadro.app` makes no network
requests. Library text indexing also stays on your Mac. Recognized text is kept as plain text in
Application Support. **Settings → Saving → Clear Library Data…** removes indexed text and
thumbnails while keeping the screenshot files.

Optional [MCP integration](docs/mcp.md) is off by default and communicates only over a private
local Unix socket with explicit client approval. Note that an MCP client receiving screenshots or
OCR text from Kadro may send that data to an external AI model provider.

## Build from source

You need macOS 14+, a current stable Rust toolchain and Xcode Command Line Tools.

```sh
git clone https://github.com/binido/Kadro.git
cd Kadro
./scripts/bundle.sh
```

The app is written to `build/Kadro.app`. Copy it to `/Applications` before enabling launch at login.
The script signs ad hoc unless `KADRO_SIGN_IDENTITY` specifies a signing identity. Rebuilding an
ad-hoc app can require granting Screen Recording access again.

The optional [MCP adapter](docs/mcp.md#install-kadro-mcp) has a separate download and build script.

For development setup, checks and a source map, see [CONTRIBUTING.md](CONTRIBUTING.md).

## Contributing

Bug reports, documentation, testing and focused pull requests are welcome.
Start with the [contribution guide](CONTRIBUTING.md),
[report a bug](https://github.com/binido/Kadro/issues/new?template=bug_report.yml), or
[suggest an improvement](https://github.com/binido/Kadro/issues/new?template=feature_request.yml).

## License and credits

[MIT](LICENSE) · Built by [binido](https://github.com/binido).

Kadro includes [Space Grotesk](https://github.com/floriankarsten/space-grotesk)
([SIL Open Font License](assets/SpaceGrotesk-OFL.txt)) and [Lucide](https://lucide.dev)
([ISC License](assets/icons/LICENSE)).
