# Kadro MCP server

[← README](../README.md) · [Русский README](../README.ru.md) · [User guide](guide.md)

`kadro-mcp` is an optional local [Model Context Protocol (MCP)](https://modelcontextprotocol.io/)
stdio adapter that lets AI coding agents such as Codex, Claude Code, and OpenCode trigger Kadro
captures, run offline Apple Vision OCR and QR detection, search your screenshot library, and edit
or export images through the running `Kadro.app`.

MCP integration is **off by default**. Users who do not enable it run no IPC listener, open no
socket, spawn no extra threads, and do not need to install `kadro-mcp`.

## Architecture

```text
MCP client (Codex / Claude Code / OpenCode)
   │  MCP over stdio (JSON-RPC on stdin/stdout; logs on stderr)
   ▼
kadro-mcp (started on demand by the client)
   │  Length-prefixed JSON over ~/Library/Application Support/Kadro/mcp/kadro.sock
   ▼
Kadro.app (native AppKit main thread, ScreenCaptureKit, Apple Vision, Core Graphics)
```

- `kadro-mcp` is a thin adapter built with the official Rust MCP SDK (`rmcp`). It does not duplicate
  capture, OCR, rendering, library, or S3 logic.
- `Kadro.app` itself has no `rmcp` or async runtime dependencies.
- `kadro-mcp` is spawned on demand by the MCP client and exits when the client closes `stdin`.

## Install `kadro-mcp`

`kadro-mcp` is distributed separately from `Kadro.app` and is not included in the `.dmg` installer.

### From a GitHub release

Download `kadro-mcp-<version>-arm64.tar.gz` from the
[latest release](https://github.com/binido/Kadro/releases/latest) and place the binary on your `PATH`:

```sh
tar -xzf kadro-mcp-*-arm64.tar.gz
install -m 755 kadro-mcp /usr/local/bin/kadro-mcp
```

> [!NOTE]
> Like `Kadro.app`, release binaries are ad-hoc signed. If macOS Gatekeeper blocks `kadro-mcp`
> on first run, inspect the binary and remove the quarantine attribute only if you trust the download:
> `xattr -d com.apple.quarantine /usr/local/bin/kadro-mcp`.

### From source

```sh
git clone https://github.com/binido/Kadro.git
cd Kadro
cargo build --release --locked -p kadro-mcp
install -m 755 target/release/kadro-mcp /usr/local/bin/kadro-mcp
```

To build, sign, and package the release tarball locally:

```sh
./scripts/bundle-mcp.sh
```

## Enable and disable in Kadro

1. Open **Kadro → Settings → General → Advanced**.
2. Check **Enable MCP integration**.
3. Use **Copy Configuration…** to copy a ready-to-paste snippet for Claude Code, Codex, OpenCode,
   or generic JSON clients.
4. Click **Revoke Permissions** at any time to disconnect all active sessions and forget all
   "Always Allow" clients.

Unchecking **Enable MCP integration** immediately closes every active MCP session, cancels any
pending MCP capture or prompt, removes `kadro.sock`, and deletes temporary session images.

## Client configuration

Replace `/usr/local/bin/kadro-mcp` below with the path where you installed `kadro-mcp`.

### Codex

Using the CLI:

```sh
codex mcp add kadro -- /usr/local/bin/kadro-mcp
```

Or in `~/.codex/config.toml` (or a trusted project's `.codex/config.toml`):

```toml
[mcp_servers.kadro]
command = "/usr/local/bin/kadro-mcp"
tool_timeout_sec = 120
```

Verify with `codex mcp list` or `/mcp` inside a Codex session.

### Claude Code

Using the CLI:

```sh
claude mcp add --transport stdio kadro -- /usr/local/bin/kadro-mcp
```

Add `-s user` to make it available across all projects, or `-s project` to write `.mcp.json`.

Or using JSON (`.mcp.json` / `~/.claude.json`):

```json
{
  "mcpServers": {
    "kadro": {
      "type": "stdio",
      "command": "/usr/local/bin/kadro-mcp"
    }
  }
}
```

Verify with `claude mcp list` or `/mcp` inside Claude Code.

### OpenCode

In `~/.config/opencode/opencode.jsonc` (or project `opencode.json`):

```json
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "servers": {
      "kadro": {
        "type": "local",
        "command": ["/usr/local/bin/kadro-mcp"]
      }
    }
  }
}
```

## Tools

All image operations reference opaque handles (`img_...` for images created during the current MCP
session, or `lib_...` for entries returned by `search_library`). Arbitrary filesystem paths are
never accepted.

### Status

| Tool | Description | Confirmation |
| --- | --- | --- |
| `get_status` | Reports whether Kadro is running, MCP status, macOS Screen Recording and Accessibility permissions, and whether library/upload are enabled. Never exposes Keychain secrets or credentials. | Client session approval when Kadro is listening |

### Capture

Capture tools return an `image_id`, pixel metadata, and (when `include_image` is `true`, the
default) standard MCP image content. Only one capture can run at a time; concurrent capture calls
fail cleanly with `capture_in_progress`.

| Tool | Key parameters | Confirmation |
| --- | --- | --- |
| `capture_region` | `include_image`, `save`, `max_dimension`, `timeout_seconds` | Interactive region overlay (Esc cancels) |
| `capture_screen` | `display_index`, `include_image`, `save`, `max_dimension`, `timeout_seconds` | Explicit macOS alert every time |
| `capture_window` | `mode` (`interactive` or `active`), `include_image`, `save`, `max_dimension`, `timeout_seconds` | Interactive window picker (`interactive`) or explicit alert (`active`) |
| `capture_scrolling` | `include_image`, `save`, `max_dimension`, `timeout_seconds` | Interactive region + scroll HUD (Esc cancels) |
| `capture_repeat` | `include_image`, `save`, `max_dimension`, `timeout_seconds` | Explicit macOS alert every time |

### Recognition and inspection

| Tool | Key parameters | Notes |
| --- | --- | --- |
| `recognize_text` | `image_id`, `language`, `single_line` | Runs Apple Vision offline in Kadro's short-lived child process so ML models do not stay resident in memory. |
| `recognize_codes` | `image_id` | Detects QR codes and barcodes offline and marks `http://` / `https://` URLs. |
| `get_image_info` | `image_id` | Returns pixel width/height, Retina scale, DPI, format/UTI, color model, alpha flag, and byte size. |

### Library

| Tool | Key parameters | Confirmation |
| --- | --- | --- |
| `search_library` | `query`, `date_from` (`YYYY-MM-DD`), `date_to`, `limit` (`1..=50`, default `20`), `offset` | Explicit library access prompt (`Allow Once` / `Allow for Session` / `Deny`) |
| `get_screenshot` | `id` (`lib_...`), `include_image`, `max_dimension` | Same library access approval |

### Processing and export

Editing tools are non-destructive: each returns a new session `image_id` and leaves the source
image untouched.

| Tool | Key parameters | Notes |
| --- | --- | --- |
| `crop_image` | `image_id`, `x`, `y`, `width`, `height`, `include_image`, `max_dimension` | Pixel-accurate crop via Kadro's document renderer. |
| `resize_image` | `image_id`, `width`, `height`, `keep_aspect_ratio`, `include_image`, `max_dimension` | High-quality Core Graphics resize (`1..=16384` px). |
| `annotate_image` | `image_id`, `annotations` (`1..=200` items), `include_image`, `max_dimension` | Supports `arrow`, `line`, `rect`, `oval`, `pen`, `highlighter`, `text`, `counter`, `spotlight`, and `magnifier`. |
| `redact_image` | `image_id`, `regions` (`1..=200`), `mode` (`solid`, `pixelate`, `blur`), `strength`, `include_image`, `max_dimension` | Defaults to `solid` (irreversible flat average fill), matching Kadro's safe redaction guidance. |
| `save_image` | `image_id`, `format` (`png`, `jpeg`, `heic`, `auto`), `filename`, `downscale_retina`, `add_to_library` | Writes strictly inside Kadro's configured screenshots folder using a validated plain file name without overwriting existing files or following symlinks. |
| `upload_image` | `image_id`, `format`, `downscale_retina`, `timeout_seconds` | Uploads to Kadro's configured S3-compatible storage **only after an explicit per-call confirmation alert** showing the destination bucket and link policy. |

## Limits

- **Inline MCP image transport:** default longest edge `2048` px (configurable `64..=4096`), capped
  at `4 MiB` encoded bytes. Larger images are scaled/compressed only for the MCP transport payload;
  the full-resolution image referenced by `image_id` stays intact for OCR, cropping, saving, and
  uploading.
- **IPC frame cap:** `16 MiB` per message.
- **Library search cap:** `50` items per call (`20` by default); text excerpts truncated to `240`
  characters.
- **Edit bounds:** up to `16,384 × 16,384` px and `200` annotations or redaction regions per call.
- **Timeouts and cancellation:** interactive captures default to `120 s` (configurable `5..=300 s`);
  MCP client cancellation (`notifications/cancelled`) immediately aborts any open overlay, scroll
  HUD, or confirmation alert in Kadro.

## Security and privacy model

> [!WARNING]
> **External AI models:** Although `Kadro.app` and `kadro-mcp` run entirely on your Mac and open no
> network ports, **any MCP client that receives screenshots, OCR text, or QR payloads from Kadro
> may transmit them to an external language model provider.** Redact sensitive regions first or
> decline prompts when working with secrets.

- **Local-only IPC:** Uses a Unix Domain Socket at
  `~/Library/Application Support/Kadro/mcp/kadro.sock` inside a `0700` directory with `0600` socket
  permissions. No TCP/UDP ports are opened.
- **Kernel peer verification and explicit client authorization:** Kadro verifies the peer's EUID
  (`getpeereid`), PID (`LOCAL_PEERPID`), executable path (`proc_pidpath`), and parent process path
  (`proc_pidinfo`). Same-user ownership is never treated as sufficient trust: every new client must
  be explicitly approved in Kadro.
  - Dedicated client binaries (such as `claude`, `codex`, `opencode`) can be allowed for the
    session or remembered ("Always Allow", bound to `(client_name, peer_path, parent_path)`).
  - Generic shells and script interpreters (`sh`, `zsh`, `bash`, `node`, `python*`, `ruby`, `perl`,
    `osascript`, etc.) can only be allowed for the current session so unrelated scripts cannot reuse
    a persistent grant.
- **Per-operation consent:** Non-interactive captures (`capture_screen`, active `capture_window`,
  `capture_repeat`) and `upload_image` always ask for confirmation. Library access
  (`search_library`, `get_screenshot`, or reading a `lib_...` handle) requires explicit approval.
- **No arbitrary filesystem or command access:** Tools accept only opaque `img_...` / `lib_...`
  handles. `save_image` rejects path separators, `..`, dotfiles, and symlinks (`O_NOFOLLOW` +
  `O_CREAT | O_EXCL`), and confined reads reject symlinks, FIFOs (`O_NONBLOCK` + `fstat`), and files
  outside the screenshots folder. Generic shell execution and arbitrary `kadro://` links are not
  exposed.
- **Keychain isolation:** S3 access keys and secret keys stay in macOS Keychain and are never
  returned over IPC or MCP.
- **macOS TCC compliance:** Kadro never attempts to bypass Screen Recording or Accessibility
  permissions; missing permissions return a structured `permission_denied` error.

## Limitations

- Requires macOS 14+ and an active GUI session where `Kadro.app` is running with MCP enabled.
- Automatic scrolling in `capture_scrolling` requires macOS Accessibility permission (manual
  scrolling does not).
- Session images live in a private `0700` temporary directory under Application Support and are
  deleted as soon as the MCP client disconnects, permissions are revoked, MCP is disabled, or Kadro
  quits.
