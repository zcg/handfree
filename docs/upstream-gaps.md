# Comparison with upstream FreeHand and other Rust ports

This page records where HandFree stands against Microsoft's Python FreeHand (base 0.2.2, aligned through
`c40513b` — all 43 commits after `9ef36e8`; see `CHANGELOG.md` and `PORTING.tsv`) and what was borrowed from
the other Rust ports. It follows the shape of `freehand-for-windows`'s comparison page.

## Not ported (out of scope)

| Area | Missing here | Why |
| --- | --- | --- |
| Desktop | Electron app (`desktop/`) | Replaced by the optional native window (`--features gui`, `handfree-gui`): Fluent/GPUI instead of Electron |
| Providers | GitHub Copilot bridge | A vendor bridge around a private SDK; the three HTTP protocols cover the configured services |
| Page | Model brand icons (`/api/model-icons` answers none) | Cosmetic |
| Benchmarks | `integrations/harbor.py` | Python benchmark adapter; `scripts/bench.py` measures the CLI locally instead |
| Persistence | SQLite UI state | HandFree keeps `workbench_state.json` (same two tables' worth of data, atomic file writes, revisions map) |

## Upstream 0.2.2 items still partial or out of scope

- Interactive questions: the tool, terminal form, browser card, controller API, receipts and async answers are ported;
  cross-tab draft sampling and the full multi-question paged exchange layout are simplified.
- Web drafts: cross-tab text edits and recovery drafts for unacknowledged sends are ported; cross-tab attachment-list
  synchronization is not (HandFree keeps draft images as data URLs in the same page model).
- Terminal status: the TUI now reports OSC 7501 program status (`working`/`done`/`blocked`/`error`), OSC 9;4 tab
  progress and a `handfree ⟳` title like pi-rust, controlled by `show_terminal_progress` or
  `HANDFREE_PROGRAM_STATUS=1|0`; the native GUI and page have no equivalent terminal protocol.
- Desktop/native GUI: the web interface has FreeHand's 16 language packs; the GPUI desktop window keeps its own
  Chinese/English switch. Model brand icons and automatic desktop/PyPI installer updates are not ported (the terminal
  and GUI show a daily update notice instead). Electron-only changes from the 0.2.2 follow-up sync — installer
  restart controls, document thumbnails and the js-yaml bump — do not apply to the native window; the server-side
  update gate (`/api/ping?update=1`, ticket-guarded `/api/shutdown`) is ported.
- Background web daemon: HandFree's `handfree web` runs in the foreground (no `--background`/`--daemon`), so
  FreeHand's Windows `SetConsoleCtrlHandler` restoration for that daemon is not applicable.
- Snapshots: bounded file (10 MB) and per-turn (100 MB) sizes, 100-checkpoint/30-day retention, free-space guard and
  daily background maintenance are ported; FreeHand's per-checkpoint reference reconciliation in snapshot_gc.py is
  approximated with the existing shared store and `git gc --auto`.
- Persistent reasoning for GPT-6.3 Astra and automatic instruction caching are ported; provider-specific catalog
  metadata extras and OpenRouter model metadata beyond pricing are not.
- Additional folders for file completion are ported for the terminal (`@` completion, `/add-dir`, `/remove-dir`); the
  browser file picker does not yet show them.

## HandFree's own additions

- Native desktop window behind the optional `gui` feature (`handfree-gui`): Fluent Design components on GPUI,
  same `Controller` and session files as the terminal and page. First milestone is chat (sessions, live events,
  composer, model/context header, theme toggle); file/Git/terminal workbench panels are not there yet.
- Optional syntect/two-face highlighting of fenced code blocks (`--features syntax`), bounded (64 KiB, 4096-byte
  lines, 2000 lines) with a role cache and plain-text fallback.
- `/prevent-sleep off|working|always` (Windows `SetThreadExecutionState`, Linux `systemd-inhibit`, macOS `caffeinate`).
- Terminal: `vte`-based control-sequence filtering, colour-depth negotiation (24-bit / 256 / 16 / none), OSC 11
  auto-theme probe, row-level frame diffing, logical-line search across soft wraps, paste folding, vim keys.
- Clipboard: native Win32 reads (`CF_HDROP`, `CF_UNICODETEXT`, `CF_DIB`/`CF_DIBV5` including `BI_BITFIELDS`),
  PowerShell only as a fallback.
- Model picker cache (fresh 600 s in memory, stale-while-revalidate, one background refresh per connection).

## Regressions checked from `freehand-for-windows`'s fix list

All of the following are present in this tree (the file/behaviour named beside each); the fixed entries are
covered by the unit/differential suites where noted:

- Custom `api_base` without `api_key_env` does not send `OPENAI_API_KEY` (`agent::Config` sanitisation at open and
  `providers::key_env`).
- Malformed tool arguments reach the model as an error instead of running an empty command (`invalid_arguments`
  checks in the agent's tool-call path).
- Background jobs started with `nohup CMD &` survive a normal exit on Windows (Job Object limit removed on normal
  exit; timeout/Esc still kills the tree).
- Compaction defaults use reserve/keep-recent 16,384 / 20,000 (`compaction.rs`).
- `/rewind` cuts only at the person's messages (`control::rewind_preview` / `rewind`).
- A broken `transcript.json` falls back to `.state/transcript.last_good.json` (`agent::Session` open).
- Trash retention uses `.trashed-at`, not folder mtime (`maintain::gc`).
- `/login` with `--default` (or a service chosen in the picker) saves the default connection.
- Request bodies are traced so `trace --verify` can check them; certificate errors are not retried as stream
  errors (TLS is in `providers/http.rs` / `auth.rs`).
- A tool call with an unusable service choice is not retried when the broker reports an error; ACP
  `session/cancel` returns without waiting for the turn.

## Portable differences

- The CLI, terminal, page and ACP share one UI-neutral core (`src/lib.rs` modules); `src/main.rs` is a thin
  wrapper around `cli::main`.
- The optional GUI currently uses the component library from a local path
  (`../../gpui/fluent-gpui-components/src/fluent-gpui-components`) and pins `gpui-fast` to the revision the
  library uses. Building `--features gui` elsewhere needs that checkout (or a matching git dependency).
- The GUI composer uses the component library's multi-line `TextBox` with IME support; the terminal keeps its own
  composer.
