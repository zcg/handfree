# Windows internals

How HandFree handles the places where the Python FreeHand assumes POSIX. The implementation lives in
`src/platform/` (`win.rs` behind `cfg(windows)`, with the Unix half beside it) and `src/proc.rs`; nothing outside
that layer names an operating system.

## Shell selection

The default shell is chosen per command from the `shell` setting (`settings.rs`), then the platform default:
`pwsh` when installed, else `powershell`, else `cmd` on Windows; `bash -lc` then `sh -lc` on Unix. Commands run in
the session's working folder with the session's environment. `FREEHAND_BASH`/explicit `shell` settings override the
default; Git Bash is discovered when it is on `PATH` or installed at its standard locations.

## Process trees and background jobs

- Each command starts in a Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, so a timeout or `Esc` terminates
  the whole tree (`TerminateJobObject`, with a Toolhelp32 walk as fallback). Children cannot escape the job.
- When a command exits on its own, the kill-on-close limit is lifted before the job is closed, so `nohup CMD &`
  and detached background jobs keep running. A timeout or cancellation still kills everything in the job.
- Console control (`SetConsoleCtrlHandler`) turns Ctrl-C/Ctrl-Break and console close into the same cancellation
  flag the terminal uses; `handfree acp` installs it so an editor stopping it with SIGTERM does not kill a turn
  mid-response.

## File locks and atomic writes

- `FileLock` wraps `LockFileEx` and releases on drop; Unix uses `flock`. Separate lock files (`config.lock`,
  `auth.lock`, session locks) guard read-modify-write and token refreshes; reads do not take them.
- `atomic_write` writes a temporary file beside the target, flushes, then renames (`MoveFileEx`/rename). Retries
  cover the brief sharing violations Explorer, Defender or the indexer cause on a new file.
- Private files use a DACL granting the current user alone on Windows, mode 0600 elsewhere
  (`platform::restrict_to_current_user`); `safepath` opens without truncating and checks hard links before
  replacing.

## Clipboard and images

`src/platform/clipboard.rs` reads the clipboard natively on Windows (`src/platform/clipboard_win.rs`):

| Format | Support |
| --- | --- |
| `CF_HDROP` | copied files, in clipboard order (screenshots copied as files become attachments) |
| `CF_UNICODETEXT` | UTF-16 text, normalised to `\n` |
| `CF_DIB` / `CF_DIBV5` | 24- and 32-bit uncompressed bitmaps, `BI_RGB` and `BI_BITFIELDS`/`BI_ALPHABITFIELDS` masks → PNG |

`OpenClipboard` is retried briefly (another app may hold it for a few milliseconds while copying). If the native
read cannot open the clipboard or meets a bitmap format the decoder does not handle, the previous PowerShell path
is used as a fallback (`Get-Clipboard -Format FileDropList`/`Raw`/`Image` with a bounded 4–5 s timeout). Ordinary
text and file pastes therefore start no process at all.

Unix uses `wl-paste` on Wayland and `xclip` on X11 with the same bounded wait. Images sent to a model are decoded
in `attachments.rs` (pure Rust `image`, 4 MiB budget, PNG/JPEG/WebP/GIF), scaled and re-encoded when too large.

## Terminals (ConPTY)

User terminals in the browser workbench use `portable-pty` (`src/terminals.rs`): ConPTY on Windows and
`forkpty` on Unix, with resize, input, and a 1,000,000-byte output ring. The default shell follows the same
`shell` setting as the bash tool (PowerShell on Windows, bash/sh elsewhere).

## MCP brokers and daemon transport

`freehand mcp daemon NAME` keeps one stdio MCP server alive. On Windows it listens on a random loopback port and
writes its address, a 192-bit random token and pid to `%FREEHAND_HOME%\mcp\<hash>.json`; the token is compared in
constant time and the broker exits after 300 idle seconds. Unix uses a 0600 Unix domain socket with the same
protocol; child processes are created with `DETACHED_PROCESS` on Windows and `setsid` on Unix.

## TLS and proxies

TLS uses `rustls` with the Mozilla root bundle (`rustls-native-certs` is also linked); certificate errors are
reported as certificate errors and not retried as stream failures. Proxy selection follows Python's `urllib`
rules per URL: scheme-specific variables, `ALL_PROXY` fallback, `NO_PROXY`, and never a proxy for loopback.
`SSL_CERT_FILE` adds a PEM root on both platforms.

## Console setup

- At startup the console code page is switched to UTF-8 and virtual-terminal processing is enabled; the previous
  state is restored on exit.
- The terminal interface uses synchronized updates (`ESC[?2026h`/`l`), writes one frame in one `write_all`, and
  diffs rows so an idle prompt writes only the envelope. Scrollbar and input rows are included in the row cache.
- Inherited terminal modes that change input (`?5522` Kitty paste events, Kitty keyboard protocol flags, mouse
  modes) are cleared on entry; the keyboard protocol is pushed on the alternate screen's own stack and popped
  before leaving it. Windows receives a keyboard reset first so a previous program's flags cannot turn Ctrl-C
  into CSI-u text.
- `HANDFREE_KEYLOG=<file>` records each key, paste and submit for input diagnostics.
- Links open with `ShellExecuteW` on Windows; `open`/`xdg-open` elsewhere.

## Installer

`scripts/install.ps1` installs to a directory already on `PATH` when writable (`~/.local/bin`, `~/bin`,
`$CARGO_HOME/bin`), verifies `SHA256SUMS`, and updates the user `PATH` in one marked block. `scripts/install.sh`
does the same for Unix, including a static musl Linux binary.
