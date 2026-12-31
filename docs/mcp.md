# Kadro MCP server

[← README](../README.md) · [User guide](guide.md)

`kadro-mcp` is an optional local [Model Context Protocol (MCP)](https://modelcontextprotocol.io/)
stdio adapter that lets AI coding agents such as Codex, Claude Code, and OpenCode trigger Kadro
captures, run offline Apple Vision OCR and QR detection, search your screenshot library, and export
images through the running `Kadro.app`.

MCP integration is **off by default**. For ordinary screenshots, install only [Kadro.app](../README.md#install).
To use the 11 MCP tools, install the matching adapter, [enable integration](#enable-and-disable-in-kadro)
and [configure your client](#client-configuration).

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
  capture, OCR, library, or export logic.
- `Kadro.app` itself has no `rmcp` or async runtime dependencies.
- `kadro-mcp` is spawned on demand by the MCP client and exits when the client closes `stdin`.

## Install `kadro-mcp`

`kadro-mcp` is distributed separately from `Kadro.app` and is not included in the `.dmg` installer.

### From a GitHub release

Download the Apple Silicon archive from the [latest release](https://github.com/binido/Kadro/releases/latest).
In the download directory, run the following commands for 0.16.0. Adjust the version for other releases.

```sh
tar -xzf kadro-mcp-0.16.0-arm64.tar.gz
mkdir -p "$HOME/.local/bin"
install -m 755 kadro-mcp "$HOME/.local/bin/kadro-mcp"
```

Release binaries are signed ad hoc. If macOS blocks the binary, review the
[first-launch instructions](../README.md#install).

### From source

With the [build prerequisites](../README.md#build-from-source) installed, run these commands
from the repository root. The script signs the adapter and packages a release archive.

```sh
./scripts/bundle-mcp.sh
mkdir -p "$HOME/.local/bin"
install -m 755 build/mcp/kadro-mcp "$HOME/.local/bin/kadro-mcp"
```

## Enable and disable in Kadro

1. Open **Kadro → Settings → General → Advanced**.
2. Check **Enable MCP integration**.
3. Use **Copy Configuration…** to copy a configuration snippet for Claude Code, Codex, OpenCode,
   or generic JSON clients.
4. Check the executable path in the snippet. After loading it in your client, call `get_status`
   and approve the connection in Kadro. If `kadro_running` is false, check that the app is open
   and integration is enabled.

**Revoke Permissions** disconnects active sessions and clears remembered approvals.

Unchecking **Enable MCP integration** immediately closes every active MCP session, cancels any
pending MCP capture or prompt, removes `kadro.sock`, and deletes temporary session images.

## Client configuration

Run `echo "$HOME/.local/bin/kadro-mcp"` to see the absolute path for the installation above.
Use that path for the executable in copied snippets and in the examples below. Kadro checks
Homebrew, `/usr/local/bin` and the app’s executable directory when suggesting a path. It does
not check `~/.local/bin`.

### Codex

To register the adapter from a terminal, run

```sh
codex mcp add kadro -- "$HOME/.local/bin/kadro-mcp"
```

Or in `~/.codex/config.toml` (or a trusted project's `.codex/config.toml`):

```toml
[mcp_servers.kadro]
command = "/usr/local/bin/kadro-mcp"
tool_timeout_sec = 120
```

Verify with `codex mcp list` or `/mcp` inside a Codex session.

### Claude Code

To register the adapter from a terminal, run

```sh
claude mcp add --transport stdio kadro -- "$HOME/.local/bin/kadro-mcp"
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

For a first capture, call `capture_region` with `{"include_image": false}` and select a region.
Pass the returned `image_id` to `recognize_text` in the same session. This sends the recognized
text to the client without attaching the screenshot. Capture tools default to `save: false`.
Set `save` to `true` to keep a file in the screenshots folder after the session ends.

All image operations reference opaque handles (`img_...` for images created during the current MCP
session, or `lib_...` for entries returned by `search_library`). Arbitrary filesystem paths are
never accepted.

### Status

| Tool | Description | Confirmation |
| --- | --- | --- |
| `get_status` | Reports whether Kadro is running, MCP status, macOS Screen Recording and Accessibility permissions, and whether the library and repeat region are available. | Client session approval when Kadro is listening |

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

### Recognition

| Tool | Key parameters | Notes |
| --- | --- | --- |
| `recognize_text` | `image_id`, `language`, `single_line` | Runs Apple Vision offline in Kadro's short-lived child process so ML models do not stay resident in memory. |
| `recognize_codes` | `image_id` | Detects QR codes and barcodes offline and marks `http://` / `https://` URLs. |

### Library

| Tool | Key parameters | Confirmation |
| --- | --- | --- |
| `search_library` | `query`, `date_from` (`YYYY-MM-DD`), `date_to`, `limit` (`1..=50`, default `20`), `offset` | Explicit library access prompt (`Allow Once` / `Allow for Session` / `Deny`) |
| `get_screenshot` | `id` (`lib_...`), `include_image`, `max_dimension` | Same library access approval |

### Export

| Tool | Key parameters | Notes |
| --- | --- | --- |
| `save_image` | `image_id`, `format` (`png`, `jpeg`, `heic`), `filename`, `downscale_retina`, `add_to_library` | Writes strictly inside Kadro's configured screenshots folder using a validated plain file name without overwriting existing files or following symlinks. |

## Limits

- **Inline MCP image transport:** default longest edge `2048` px (configurable `64..=4096`), capped
  at `4 MiB` encoded bytes. Larger images are scaled/compressed only for the MCP transport payload;
  the full-resolution image referenced by `image_id` stays intact for OCR and saving.
- **IPC frame cap:** `16 MiB` per message.
- **Library search cap:** `50` items per call (`20` by default); text excerpts truncated to `240`
  characters.
- **Timeouts and cancellation:** interactive captures default to `120 s`. Screen, active window and
  repeat captures default to `60 s`. Set `timeout_seconds` between `5` and `300`.
  MCP client cancellation (`notifications/cancelled`) immediately aborts any open overlay, scroll
  HUD, or confirmation alert in Kadro.

## Security and privacy model

> [!WARNING]
> **External AI models:** Although `Kadro.app` and `kadro-mcp` run entirely on your Mac and open no
> network ports, **any MCP client that receives screenshots, OCR text, or QR payloads from Kadro
> may transmit them to an external language model provider.** Decline prompts when working with
> sensitive content.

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
  `capture_repeat`) always ask for confirmation. Library access (`search_library`,
  `get_screenshot`, or reading a `lib_...` handle) requires explicit approval.
- **No arbitrary filesystem or command access:** Tools accept only opaque `img_...` / `lib_...`
  handles. `save_image` rejects path separators, `..`, dotfiles, and symlinks (`O_NOFOLLOW` +
  `O_CREAT | O_EXCL`), and confined reads reject symlinks, FIFOs (`O_NONBLOCK` + `fstat`), and files
  outside the screenshots folder. Generic shell execution is not exposed.
- **macOS TCC compliance:** Kadro never attempts to bypass Screen Recording or Accessibility
  permissions; missing permissions return a structured `permission_denied` error.

## Limitations

- Requires macOS 14+ and an active GUI session where `Kadro.app` is running with MCP enabled.
- Automatic scrolling in `capture_scrolling` requires macOS Accessibility permission (manual
  scrolling does not).
- Session images live in a private `0700` temporary directory under Application Support and are
  deleted as soon as the MCP client disconnects, permissions are revoked, MCP is disabled, or Kadro
  quits.
