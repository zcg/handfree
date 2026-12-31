# Changelog

All notable changes to handfree are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [0.5.2] - 2026-12-31

Syncs Microsoft FreeHand through `c40513b` (43 commits after `9ef36e8`), and adds terminal status reporting for
terminals such as REX (OSC 7501, OSC 9;4 progress, and a working/idle window title, following pi-rust's protocol).

### Added

- Gateway model routing: `claude-` names take Anthropic Messages; Gemini, DeepSeek, Kimi, Moonshot, Qwen, QwQ, GLM,
  ChatGLM, MiniMax, Grok, GPT-OSS, Llama, Gemma, Phi and the Mistral family take Chat Completions; other names take
  Responses. `gateway.model_providers` maps exact model IDs or `prefix-*` patterns to a protocol (exact wins, then
  longest prefix), validated in connection/advanced settings.
- Queued messages keep their own model and reasoning effort: each queue entry records its model, connection, offered
  efforts and effort; `queue-effort` lets the page change a waiting entry's effort; a queued turn runs on its own
  model/effort while the chat's pending choice stays for after the queue.
- Terminal status reporting in the TUI: probes OSC 7501 support at startup, reports `working`, `done`, `error` and
  `blocked` (with question title) with the session title and `app=handfree`, writes OSC 9;4 progress in the tab bar,
  and sets the tab title to `handfree ⟳` while working. `show_terminal_progress` or
  `HANDFREE_PROGRAM_STATUS=1|0` controls it; the status is cleared on exit.
- Web: pasting a copied hyperlink inserts the visible URL; send time on hover for user messages; the queue shows the
  next message and collapses the rest with a count; model/effort labels for queued rows; Markdown preview resolves
  relative links from the document's directory; sent image previews are released when leaving a conversation.
- Web: cross-tab draft edits are picked up when reopening a chat; an unacknowledged send keeps a recovery draft until
  the event stream shows the message arrived; leading spaces that make a slash command literal are preserved on retry.
- Snapshots copy borrowed project objects that the project has not committed (amended/staged-then-unstaged content),
  and check that all saved objects exist before restoring or deleting anything.
- Server: reply links and images prefer the working directory and fall back to the session directory (including
  `../<session>/` labels); idle session controllers are capped at 8 with request-held protection; `/api/ping?update=1`
  and ticket-guarded `/api/shutdown` expose and enforce safe update restart state.
- Windows settings reads retry briefly while the config file is being replaced.

### Fixed

- `retry_budget_s` accepts 0 and fractional seconds; `bash_timeout_s` stays 1–86400.
- Git diffs and commit patches run with `core.quotePath=false`, so Cyrillic and other non-ASCII filenames show
  correctly; missing-newline markers stay out of diff line numbers.
- Workbench: commit message drafts survive rejected commits and persist across reloads; the latest selected diff,
  folder and panel tab win when responses arrive out of order; Git diff line numbers open review feedback; setup
  scripts run in the new worktree's session even after switching chats.
- Web: a late settings/title response no longer changes another conversation; Stop stays visible; long-conversation
  search loads pages in one batch (fast find); toasts keep the newest three scrollable and stay reachable in small
  windows; About actions wrap; sidebar section toggles are real buttons with accessible names.
- Web terminal: clipped main-screen output is restored when the window widens; pending wrap survives style/query
  sequences; saved cursors stay on screen after resize; cursor stays visible when overwriting wide characters;
  combining marks attach to the preceding cell.
- TUI history keeps literal `[Image #N]` text that is not an attachment; update checks keep running daily during an
  interactive session.

### Not ported (out of scope or desktop-specific)

- Electron installer/update UI (`desktop/`), Electron document thumbnails and js-yaml bump: HandFree uses its native
  GUI; the web update protocol endpoints above are ported, the Electron controls are not.
- `freehand web --background` daemon Ctrl+C restoration: HandFree has no background web-server mode.

## [0.5.1] - 2026-12-30

- `/model` and every other model picker now ask the connection for its current model list on every open instead of
  trusting a 10-minute memory cache, so a model or parameter changed on the gateway shows up immediately; only a
  failed request falls back to the saved list with the error shown.
- GUI Trash groups deleted conversations by project folder, each project starts collapsed and opens on click, and
  the page scrolls correctly when a project holds many conversations.

## [0.5.0] - 2026-12-30

Aligns with official FreeHand 0.2.2 through `9ef36e8`, updates the crossterm fork to upstream master (2026-12-26), and
fixes the terminal issues reported from daily use.

### Fixed

- Terminal input area: the mouse wheel over the input walks the sent-message history again (stepping over `/commands`),
  and ↑/↓ move through the history at the first/last row of the input; moving between wrapped rows inside a multi-line
  input still works.
- A bash command that is a Python script or heredoc is drawn as its first line plus a `+N lines` note, never as the
  whole script. Every log line widens tabs and drops control bytes before drawing, so tabs or escapes can no longer
  corrupt the frame geometry.
- Ctrl-D/`/quit` leaves a clean terminal: the old scrollback is no longer reprinted after restoring the terminal, and
  the screen plus scrollback are cleared before the shell prompt returns.
- The terminal exit path clears both screen and scrollback (`2J`, `3J`, home) after leaving the alternate screen.
- Persistent MCP servers now run once per project folder (their cwd, git root or current folder is part of the daemon
  signature), instead of sharing one daemon across projects.
- Provider retries: `credit_balance_exhausted` is non-retryable and reports no credit; HTTP 413 payload errors are no
  longer mistaken for context overflow; HTTP 5xx context-overflow responses are not retried with `Retry-After`;
  OpenRouter BYOK spend is counted; streamed Chat tool calls assemble correctly when `index` is omitted or reused.
- Context exhaustion (`model_context_window_exceeded`) stops the turn without running or replaying partial output.
- Reasoning items removed by the Responses API are pruned from the transcript; message `phase` is preserved; an
  append-only mid-turn image edit keeps the reasoning prefix.
- Transcript edits: offline edits stay provisional on resume, mid-turn tool calls and results are saved as they run,
  and a rejected edit restores the last accepted transcript plus the current turn's messages/tool results.
- Terminal Markdown links use the browser link teal; resumed sessions pick up the selected model's context window;
  session hooks now include `on_session_end` and pair start/end across folder/session switches; git push never pushes a
  branch started from `origin/main` onto `main`.
- Interactive `request_user_input`: model can ask 1–3 short questions (options or free text), wait or continue and
  answer asynchronously; terminal shows a picker/form, browser shows a question card, settings add a Proactive
  questions switch, and config defaults it on.
- Web interface: FreeHand's 16 language packs (English, 简体中文, 繁體中文, 日本語, 한국어, Español, Français, Deutsch,
  Português (Brasil), Русский, Italiano, Türkçe, Tiếng Việt, Bahasa Indonesia, Polski, Українська).
- Persistent reasoning for `gpt-6.3-astra` on OpenAI's Responses API with an API key (deadline replay, clock tool,
  compaction deadline preservation, `/effort persistent`, `--effort persistent`) and automatic instruction caching on
  Astra.
- Snapshot safety: 10 MB per-file limit, 100 MB per-turn budget, 512 MB free-space guard, 100-checkpoint/30-day
  retention and a daily background maintenance sweep; partial downloads are skipped.
- Daily update notice in the terminal and desktop status (`handfree <version> is available: handfree update`), stored
  in `update.json`, at most one check a day; `update_check: false` or `FREEHAND_NO_UPDATE_CHECK=1` turns it off.
- Windows terminal no longer registers a taskbar AppUserModelID or shows the tray balloon notification (which left a
  transparent, unclickable tray icon). Terminal turn notifications follow Codex/Grok: OSC 9 on iTerm2, WezTerm, Warp
  and Rex, OSC 99 on Kitty, OSC 777 on Ghostty/VTE-family terminals, BEL elsewhere, with tmux DCS passthrough;
  `notify` also accepts `osc9`, `osc777`, `osc99` or `bell` to force a protocol. The GUI notifier now creates its
  hidden tool window and tray icon only while showing a balloon and removes it afterwards.
- Additional folders for `@` file completion: `/add-dir` and `/remove-dir` save per-project folders, and the terminal
  index searches them without changing the working directory.

### Changed

- crossterm dependency moved to `zcg/crossterm` rev `c1164c2`, which merges upstream master through 2026-12-26 (ESC ESC
  as Alt+Esc, keypad Begin/Enter, modifyOtherKeys, decimal keyboard-enhancement flags, F15–F20, mouse NaN/unknown SGR
  handling, Windows Ctrl/Alt/surrogate fixes and negative console-size clamping) while keeping the Windows VT input
  and Windows Kitty keyboard patches.
- Terminal model picker shows standard input/cache/output USD prices per million tokens.
- Web: sent messages are right-aligned bubbles, failed turns use a warning mark instead of red text, Markdown tables
  keep rows without outer pipes, and links/attachments in replies render more cleanly.

## [0.4.1] - 2026-12-22

Syncs official FreeHand 0.1.6 and the fixes after it through `e8dfbed` (#300, #488, #570, #739, #770, #772, #803,
#824, #825, #833, #835, #836, #848, #851, #852, #853, #854, #856, #858, #868, #871, #885, #913, #930, #931, #932).

### Added

- A personal status line above the terminal footer (FreeHand #739): `status_line` (or `footer_command`) in the user's
  `config.json` runs a shell command in the background with a JSON payload on stdin; its first stdout line keeps ANSI
  colours, is clipped to the terminal width, refreshes after turns and `/model`/`/effort`, and optionally on idle
  `refresh_s`. The model never sees it.
- Complete skills anywhere in a terminal prompt (FreeHand #772): `/name` in the middle of a message offers only
  skills, Enter/Tab inserts the name without sending, and inline references expand once each while skipping inline
  and fenced code examples. The browser composer expands inline skills too.
- `instruction_fallbacks` in settings (FreeHand #770): AGENTS.md stays first; a directory without it reads the first
  configured fallback that exists (default `CLAUDE.md`; `[]` disables fallbacks).
- Sidebar browsing and search (FreeHand #931): `GET /api/sidebar` pages conversations, a project's sessions and
  projects with server-side filtering; the page opens paginated searchable lists without leaving the open chat and
  restores the previous list and scroll position on Back.
- One-connection-at-a-time model picker (FreeHand #833): the web picker has a connection switcher, browses one
  connection at a time, and searches across connections on demand.

### Changed

- Initial file snapshots are taken in the background (FreeHand #835): a text-only reply finishes without waiting for
  the checkpoint, commands still wait for it through `tools_gate`, and message records stay in order when a reply
  finishes first.
- User-turn counting reads journal kinds directly instead of rebuilding the timeline (FreeHand #824), and journal
  records are separated by LF only so Unicode line separators inside a message cannot shift a rewind.
- TCP connections share one deadline across resolved addresses and alternate address families (FreeHand #854,
  WebSocket connector); the HTTP client's connect timeout already covers resolve + connect.
- Windows Explorer reveal uses one `/select,"path"` argument and tolerates Explorer's exit code 1; snapshot git calls
  force `core.autocrlf=false` and treat any drive root as root.

### Fixed

- Terminal pickers and the external editor no longer leave stale rows behind: anything drawn outside the row cache
  marks the log for a full repaint, and `/resume` forces a full repaint when switching sessions.
- Model and authentication requests refuse redirects with a clear message instead of following them (FreeHand #803).
- `invalid_prompt` stream failures are terminal instead of retried (FreeHand #825).
- Replayed Responses `output_item.done` events replace the item at their `output_index` instead of duplicating it,
  in both SSE and WebSocket streams (FreeHand #570).
- Anthropic model listing at a custom endpoint requires an explicitly selected key and never falls back to ambient
  credentials (FreeHand #913).
- Git stage/unstage/discard and diff operate on the selected symbolic link itself and never follow its target out of
  the repository (FreeHand #932).
- Checkpoint indexes are written atomically under the snapshot lock, and concurrent checkpoint updates cannot lose
  entries (FreeHand #488). Undo/rewind/restore refuse a checkpoint that is no longer in the session (FreeHand #300).
- Session deletion (CLI `sessions rm` and the web hub) takes the checkpoint lock and refuses with a retryable 409
  while a background checkpoint is still writing, leaving the session open and its trace in place (FreeHand #885).
- Reopening a conversation while a reply streams restores the complete reply from the paired journal snapshot and
  event cursor, and SSE reconnects replace expired replay windows without losing or duplicating text (FreeHand #856).
- Web UI fixes: refresh file changes after a quick command (#836), keep other conversations' attachments when a tab
  saves its draft (#852), stable reading position when a streaming reply finishes (#858), preserve drafts and
  attachments in the original conversation after a failed send (#851), search phrases across inline Markdown
  (#853), refresh in-conversation search when switching chats (#848), unread conversations and separate running /
  unread counts in Activity (#868), and keep timeline jumps on target as reply images load (#871).
- Desktop window: the composer expands inline `/skill` references on send like the terminal and browser page, and
  reopening or following a conversation mid-reply restores the partial streamed reply from the controller's
  opening history snapshot.
- Workbench: the shared command runner no longer hardcodes `git`, so opening a folder and launching the configured
  editor work again; on Windows `.cmd`/`.bat` editors run through `cmd.exe` with quoted arguments.

## [0.4.0] - 2026-12-20

The desktop window is now part of the release, and the first thing people notice about it is that it stays
responsive: scrolling never springs back, the conversation no longer rebuilds itself every frame, and leaving a
session gives its memory back.

### Added

- **`handfree-gui` ships with every release, as its own archive.** Each platform has a core archive (`handfree`:
  terminal, web, ACP) and a desktop-window archive (`handfree-gui`), so a server can take only the core; the
  installer downloads both and puts `handfree` and `handfree-gui` on `PATH` in one go (`-NoGui` /
  `HANDFREE_NO_GUI=1` installs the core only).
- A native turn notification: when a turn ends while the window is in the background, Windows shows a toast and
  plays the notification sound (macOS and Linux use `osascript` / `notify-send`, with a bell as a fallback).
  Settable in Settings → General: system notification, bell only, or off.
- Session archive and pin: `/archive` and `/pin` (and the buttons beside the conversation title) write the same
  `archived` / `pinned` flags the browser workbench uses. Archived conversations are hidden behind a
  "Archived conversations" row in the sidebar, which can be unfolded to reopen or unarchive them.
- Sidebar status icons now say what they mean, each with a tooltip: a green activity glyph for a running turn, a
  red warning for a failed one, an amber warning for an interrupted one, a pin, and an archive mark.
- A composer expand control, shown only when the text needs more than the collapsed six lines (Shift+Enter and
  Ctrl+Enter still work as before: newline and queue).

### Changed

- The desktop **Files, Changes and Terminal** panels were removed. They repeated the browser workbench with less
  to offer — a static file list with a plain-text preview, a checkpoint diff, and a PTY drawn as stripped text
  behind a command box — so the sidebar's Workspace section is gone and the window concentrates on conversations.
  The browser workbench is unchanged.
- History polling in the desktop window went from 800 ms to 1.2 s and the session scan from 20 s to 45 s; an idle
  window now costs one timer tick and no disk traffic.

### Fixed

- **Scrolling the conversation no longer snaps back.** The timeline jump left its target set, so every repaint
  pulled the view back to that message: the wheel and the scrollbar thumb could not move it at all. The request is
  now consumed once, and a message that is not yet on screen is laid out and jumped to on the following frame.
- **The chat scrollbar can be dragged.** The overlay thumb listened for pointer movement on a 12 px track, so the
  drag stopped the moment the pointer left it; the drag is now driven by window-level listeners.
- **Background programs no longer flash console windows.** The window is a GUI-subsystem executable, so every
  console child it started (git for checkpoints and undo, shells, checkers) opened a visible console — which made
  the Changes panel look as if it kept launching terminals. Every child is now created with `CREATE_NO_WINDOW`.
- The conversation follows the bottom only while it already is there, so reading earlier messages is no longer
  interrupted by incoming text.
- Clicking **New conversation** starts one; the window used to mark the new folder as current first and then skip
  the open as a duplicate.
- A session whose `session.json` says `"project": null` keeps its folder and stays in that project's group.
- Sidebar status icons were near-black (`severity.icon_fg`); they now use the severity colour itself.
- "Show more" in a project group no longer collapses the group it belongs to.
- The window no longer holds a session's controller after leaving it: the watcher
  thread keeps a weak reference, so the parsed transcript, history index and agent state are released (measured:
  152 MB → 98 MB at rest, and switching between sessions no longer grows).
- Text output in a conversation is truncated for display, so a session with very large tool output no longer keeps
  megabytes of it alive between turns.

### Performance

- The component library no longer writes GPUI globals from render, prepaint and scroll paths. In `gpui-fast` a
  `global_mut` marks the global changed, which invalidates every retained subtree that read it — the whole
  component tree was being rebuilt every frame, which is what made the sidebar feel heavy and kept the CPU warm.
  The animator, navigation, text-box, scrollbar, expander, title-bar, dialog and progress stores now keep their
  state behind interior mutability, and only read the global.
- Hover, press and caret timers notify the drawing view instead of refreshing the window, so a hover no longer
  disables retained-subtree reuse for the frame.

## [0.3.32] - 2026-12-19

Syncs official FreeHand fixes through `5415e45` (#675, #676, #677, #774, #780, #797).

### Added

- The web interface pages long histories a page at a time (FreeHand #780): the journal is indexed incrementally
  (turn boundaries, a small parsed tail, and 420-line / 512 KiB / 32-turn limits), only the recent page is
  rendered on open, and earlier pages load on demand while preserving scroll position, a live reply, timeline
  navigation, search and the input's up-arrow history. Search loads earlier pages before walking the transcript,
  and Cmd/Ctrl+F opens the page finder while earlier turns are unloaded.

### Changed

- Sign-in, refresh, revocation and model-list requests select their HTTP proxy per URL like the provider
  transport and Python's urllib: the scheme-specific variable (with `ALL_PROXY` fallback), `NO_PROXY`, and no proxy
  for loopback. This restores environment proxy support lost in the ureq 3 migration.
- `sessions rm` prints `No answer; nothing was deleted (use -y).` when stdin ends at the confirmation prompt
  (FreeHand #797).

### Security

- Selected API keys are trimmed and validated before they reach a request header (FreeHand #677): keys with control
  or non-ASCII characters are refused with an error naming only the environment variable, never the value; model
  discovery (CLI `models`/`check`, terminal picker, workbench connection editor and browser picker) uses the same
  check and reports the error instead of sending or echoing the key.
- `safepath` opens without truncating and checks the hard-link count before erasing the old contents, so a hard
  link raced in after the metadata check cannot lose data.
- A session being moved to trash refuses new turns for the move window; the trash timestamp stays in the trash for
  `gc`'s retention check and is cleared when a session is restored.

### Fixed

- Budgeted sessions stop when past spending is unknown instead of treating it as zero (FreeHand #675), a zero
  budget stops before the first request, and each part of a split summary checks the budget before spending more.
- Resuming recovers turn numbers from existing outputs and journal records when `meta.json` has no usable turn,
  marks spending unknown when the meta file has no cost counter, validates `transcript.json` (wrapped or top-level
  list of objects), falls back to a validated `transcript.last_good.json`, and refuses to start rather than
  overwrite an invalid transcript (FreeHand #676). Journal records cut mid-line or mid-character are tolerated.
- A compaction the service rejects is rolled back to the pre-compaction history (including queued messages) and the
  turn stops instead of paying for the same summary again (FreeHand #774); Anthropic thinking is stripped from
  kept copies only, leaving the archive and rollback transcript intact.
- Paged history keeps the first turns on a rewind (FreeHand #780), bounds reads to the snapshot length, does not
  cache half-written records, does not panic when a single record exceeds the tail byte cap, treats a missing
  journal as an empty page, and loads `transcript.json` only when an old clipped entry needs it. `history=sent`
  requires a cursor like FreeHand.
- MCP and SSE readers accept a line whose data fills the byte ceiling and ends with a newline.
- Every terminal-interface mutex lock goes through one poisoning-safe helper, so one panicked frame no longer
  makes later frames panic.

## [0.3.31] - 2026-12-18

### Changed

- Upgraded all direct dependencies to their latest compatible releases, including `jiff 1.1.1`, `image 0.25.10`,
  `ctrlc 3.5.4`, `portable-pty 0.9.0`, `libc 0.2.191`, `base64 0.23.1`, `sha2 0.11.3`,
  `regex-lite 0.1.9`, `serde 1.0.230`, `serde_json 1.0.157`, and `windows-sys 0.101.0`.
- Migrated the HTTP stack from `ureq 2` to `ureq 3.6`, with `rustls 0.23.49` and `rustls-native-certs 0.8.5`;
  `rustls-pemfile` (unmaintained) is no longer in the dependency graph and `cargo audit` is clean.
- All TLS clients share one explicit ring crypto provider (`src/net.rs`) and the platform-native root certificates;
  WebSocket mode and HTTPS agents use the same stack.
- Updated the auth, provider, MCP, model-discovery and test HTTP clients for the `ureq 3` request/response/error APIs,
  preserving status-body handling, retry-after headers, redirect rules, timeouts and proxy behavior.

## [0.3.30] - 2026-12-18

### Fixed

- `gc --dry-run` no longer creates a session lock file while asking whether a session is in use.
- MCP stdio messages have the same 8 MB line ceiling as HTTP messages, so a server cannot buffer an unbounded line.
- Added a regression test that an ordinary snapshot target is rewritten in place, preserving its inode and Unix mode.

## [0.3.29] - 2026-12-18

### Security

- Session GC and trash purge now skip a session whose turn lock is held; `trash` tries the move while holding the
  lock, so a turn cannot start between the check and the rename.
- `safepath` keeps ordinary files in place (preserving ACLs and extended metadata on Windows) and replaces only
  files with more than one hard link, using the Windows hard-link count.
- Provider responses, SSE lines and MCP HTTP lines/bodies now have explicit size ceilings.
- TUI mutexes recover from poisoning instead of panicking on every later frame.

### Fixed

- An empty transcript with missing/corrupt metadata falls back to `transcript.last_good.json`.
- Hooks keep POSIX `-c` semantics instead of running a profile-reading login shell, and their output readers get
  one second to finish after the hook exits.
- The connection editor asks for models with the picker's 10-second deadline and cached fallback instead of a
  60-second blocking refresh.

## [0.3.28] - 2026-12-18

### Security

- `sessions rm` now refuses a session whose turn lock is held instead of deleting a running session.
- `login` and `logout` serialize credential-file updates with `auth.lock`, and logout merges its token clear
  under the lock so a concurrently saved API key or refreshed token is not overwritten.
- `safepath` writes through a temporary file and rename, so a hard link inside a root cannot overwrite a file
  outside it.
- `serde_json` is updated to 1.0.157 and `serde` to 1.0.230, clearing the RustSec advisories.
- Preview connections are bounded by `CONNECTIONS_MAX` and given read/write timeouts.

### Fixed

- A missing or corrupt `.state/meta.json` no longer discards a valid `transcript.json` or lets the next save
  overwrite it with an empty conversation.
- TUI `!command` drains stdout and stderr concurrently (no deadlock on a full pipe), bounds captured and live
  output, uses the configured shell, and Esc/Ctrl-C kills the command tree instead of leaving it running.
- Hooks run through the platform shell (so they work on Windows) and drain both pipes; timed-out hooks kill their
  process tree.
- MCP requests keep one absolute deadline, so a stream of notifications cannot extend a request forever.
- Anthropic model pagination has a total deadline, cursor-repeat detection and a page cap.
- Bash tools, MCP stdio servers, ACP workers, git workbench commands, control shells and limits probes are put in
  process trees so cancellation and timeout reach descendants.
- HTTP response readers use a bounded queue with backpressure instead of buffering a whole body before the
  consumer reads it.
- A session with an invalid `config.json` refuses to start rather than silently falling back to the default
  OpenAI address.
- The browser model picker fetches the current connection's model list when opened, like the TUI `/model`.

## [0.3.27] - 2026-12-18

### Changed

- The model picker no longer relies on a timed cache: the session-start prefetch, the 30-minute TTL, the
  `models_stamp.json` check stamp and the one-minute failure quiet are gone. Opening `/model` (or choosing a model
  under `/provider`) asks the current connection's `/models` each time, so a model added to or changed on an AI
  gateway appears on the next open. If the request fails, the picker opens on the cached list and shows the error.
- An unchanged list still does not rewrite `models.json`.

## [0.3.26] - 2026-12-18

### Added

- Optional parallel bash tool execution, off by default: when the model emits several bash calls in one response
  (the providers already advertise `parallel_tool_calls`), setting `tool_concurrency` above 1 (for example 2-4,
  capped at 16) runs them concurrently in worker threads; the default `1` keeps the original one-at-a-time order.
  Results are journaled and appended to the transcript in the original call order, so every provider's pairing
  stays valid; `pre_bash` hooks and refused commands are still checked before anything runs, and a cancel kills
  every running command tree. Commands that need an earlier result belong in a later turn (where the model waits for
  it) or in one chained command.
- `tool_concurrency` is copied into new sessions from `config.json` like the other harness settings.
- When parallel execution is enabled, the Anthropic prompt-cache keep-alive refresh during a batch runs in the
  background, so it never delays dispatching the next queued command or handling a finished one; the TUI shows the
  running command count while a batch works.

## [0.3.25] - 2026-12-18

Follows FreeHand 0.1.5 (`f0e2395`).

### Added

- Anthropic prompt-cache keep-alive while a long command runs (FreeHand #715): `cache_keepalive_s` (default 240s;
  `0` or `null` disables) refreshes the last cached request with zero output every interval, and
  `cache_keepalive_max` caps refreshes per command. Refreshes are counted and journaled as `cache_keepalive`;
  partial rewrites, an expired cache, unknown prices, the next read's savings or `max_cost_usd` stop them, and a
  refresh that misses or is refused (400/404/422) turns it off for the rest of the session. It never delays a
  cancel or a command timeout.

### Security

- Git reads made by the Git panel and header (FreeHand #743) run with hooks, signature checks and content filters
  turned off and `--no-optional-locks`; submodules are compared by commit, and a changed file whose attributes name
  a filter that was turned off is shown as "not checked".
- A push goes exactly to the remote branch shown before confirming, as one explicit refspec after `--` with the
  receive-pack program fixed and `ext::` transports disabled; a target that changed after confirming is refused
  with 409 (`expect`).
- `handfree gc`, session deletion, workspace removal and trash purge never follow a symlink out of FreeHand's home
  or workspaces folder (`src/safepath.rs`).
- Undo and rewind check every path before changing anything, refuse a restore that would go through a link, and
  write in place of a link (replacing the link) rather than through it.
- The helper-launch hardening in #743 (`pylaunch.py`) does not apply: handfree is one binary with no Python helper
  processes.

### Fixed

- The workspace Shift+Enter list-continuation edit keeps the caret and scroll position in long drafts (FreeHand
  #703): list markers are edited in place instead of replacing the whole draft, and the last line is revealed only
  when the caret is at the end.
- Starting a session, resuming one and the `/` menu are much faster: `git_root` is cached per process, skill roots
  are scanned in parallel, the menu's commands are cached for the session instead of rebuilt on every message, and
  the Windows home ACL is only rewritten when the folder is not already private (it had propagated inheritance
  across every session file on every command).
- Session lists and the resume picker only read metadata for this folder's sessions, filter by the recorded
  `cwd` before opening anything else, and read only the start of a transcript for a missing title (the whole
  transcript used to be parsed for every untitled session).

## [0.3.24] - 2026-12-16

Follows FreeHand 0.1.5 (`5f69ac9`).

### Fixed

- Taking back a queued message in the page answers at once instead of hanging: `unqueue` asked for the state while
  still holding the queue's lock.
- The preview pictures of queued messages (`.state/queue/images/`) are deleted when the message is taken back,
  delivered or the turn ends, instead of staying with the session; a file left by a process that ended mid-turn is
  swept when the session is next opened.
- An image the session could not save is reported to the model as not saved instead of being pointed at a path that
  does not exist, and a failed write leaves no partial file behind.
- The input fuzz test no longer reads the real clipboard through Ctrl-V, so it runs in a fraction of a second and
  does not depend on what the machine has copied.

## [0.3.23] - 2026-12-16

Follows FreeHand 0.1.5 (`5f69ac9`).

### Added

- A message that carries images can be sent while the model works: it waits in the inbox as a text-only one
  does and is delivered with the model's next step, instead of being refused (upstream FreeHand's terminal
  refuses it). Its images are stored with the session and journaled when the message is delivered, so one
  taken back (↑) or never sent leaves no file behind; the page's steer path stores its images the same way.

## [0.3.22] - 2026-12-16

Follows FreeHand 0.1.5 (`5f69ac9`).

### Fixed

- Shift+Enter makes a new line in the input again: the Kitty keyboard protocol keeps one flag stack per screen,
  and the flag was pushed before the alternate screen was entered, so `?1049h` switched to the alternate
  screen's empty stack and Shift+Enter arrived as a plain Enter that sent the message. The flag is now pushed
  after the alternate screen is entered, popped before it is left, and pushed again when Ctrl-G returns from
  the editor.

## [0.3.21] - 2026-12-16

Follows FreeHand 0.1.5 (`5f69ac9`).

### Added

- The `login` service presets include AI/ML API (FreeHand #253): an OpenAI-compatible chat service at
  `https://api.aimlapi.com/v1`, key `AIMLAPI_API_KEY`, listed after OpenRouter. Regenerating the table from the
  tracked FreeHand also brings the presets it already had: Amazon Bedrock, Bedrock (OpenAI API), Azure OpenAI and
  Azure Foundry Claude.

### Fixed

- An MCP server over HTTP that redirects is reported as such, and the address it names never receives the
  configured headers: redirects are no longer followed (FreeHand #588).
- A folded Conversations heading in the page shows the same working or unread dot a folded project does, with the
  count in its tooltip (FreeHand #702).
- In the page, a sent message's images and files are grouped above its bubble, and the placeholder text a
  message carries when it has only images is not shown (FreeHand #680).

## [0.3.20] - 2026-12-15

Follows FreeHand 0.1.5 (`a5e3ebe`).

### Added

- An image attachment is prepared locally: up to 20 MB is accepted, and only a picture over the sending budget is
  decoded, turned upright and shrunk until it fits (`src/attachments.rs`, the `image` crate where FreeHand uses
  Pillow). The terminal, the page and the desktop all end up with the same bytes, and a picture that already fits
  is sent untouched.
- `image_max_bytes` is a setting like `context_window`: per connection, and per model in `model_options`. Eight
  images per message, as in FreeHand.
- The picker and the composer say which connection a model comes from, with the model ID's prefix when a
  connection has several sources.
- An image preview can be copied and saved.

### Fixed

- Typing is echoed as it arrives. A run of characters is no longer held in memory until the run ends, so an input
  method that commits a word at machine speed no longer leaves the box a beat behind the person typing.
- Enter after a word is the person sending it. Only a run whose newline follows its last character without a pause
  (a console typing a paste as keys), or one already folded into a token, takes the Enter as its own line break;
  before, eight characters that arrived quickly were enough to turn a message into a newline.
- Text in the input box can be selected with the mouse and is copied when the button is released; a press without
  a drag puts the cursor where it landed. Before, the press was only ever offered to the log, so nothing in the
  input could be selected or copied.
- The block at the bottom of the screen stays at the bottom: the rows a short log does not fill are cleared, so
  the input no longer floats directly under the last line. Its rows were reserved at the bottom while it was drawn
  higher up, which is why a click in the box was taken for a click in the log.
- The rows the block takes are counted as the frame draws them, the separator above the activity line and the
  blank under it included; while the model worked, the footer and the input were laid out one row lower than
  `input_top` said they were.
- A selection over a soft-wrapped line is copied as it was written: one line, not one line per row of the pane.
- The wheel over the input walks the messages only: a `/command` in the history is stepped over instead of
  stopping the scroll. ↑ and ↓ still take every entry, a command included.
- A key pressed after a paste has folded into its token lands in the box, after the token. A pause ends the run:
  before, up to four hundred milliseconds of typing went into a body nobody could see.
- A copied selection stays on screen and is cut on character boundaries: a column that landed inside a character
  could panic the interface instead of copying.
- The cells of a `!!` shell command are counted as the three the prefix takes, so a click on that row no longer
  points one character to the left.
- A paste's trailing newline is taken once: the Enter after it is the person's, and sends.
- `image_max_bytes` of zero (or absent) means no limit rather than one byte, which refused every picture.
- A file dragged into the terminal is read through the attachment limit, so a stray multi-gigabyte file cannot be
  read into memory to be refused.
- A picture that makes the decoder or the encoder fail is reported, not able to take the interface down with it.
- A paste that arrives while the cursor is moved is never written twice: when the person edited around it, their
  text stays and the run is not put back at the place it began.
- `git push --set-upstream` puts `--` before the remote and the branch, and a branch or remote whose name starts
  with `-` is refused (FreeHand `2b4cef1`).
- Rewind and undo restore only the paths they mean to: every pathspec is `:(literal)`, so a file whose name git
  reads as a glob can no longer overwrite files the turn never touched 
- On Windows a paste now arrives whole: the crossterm fork (PR #1030) turns on VT input while bracketed paste is
  enabled, so a large paste becomes one placeholder at once instead of crawling down the box a line at a time
  (upstream #737, #1217). A block that arrives as key presses slower than a burst folds the moment it crosses
  the rule, not at its end; a paste whose line breaks are carriage returns is counted by its lines like one with
  line feeds, so it folds too.
- Shift+Enter and Ctrl+Enter break the line on Windows again: with VT input on, Enter and Shift+Enter were the
  same byte unless the terminal speaks the Kitty keyboard protocol. The fork also carries eitsupi/crossterm#1,
  so Push/PopKeyboardEnhancementFlags reach Windows and Windows Terminal (via `WT_SESSION`) reports the
  modifier. Windows Terminal 1.25 or newer.
- A message leaves the input box the moment it is sent, instead of staying in it until the next prompt resets the
  box (a reminder, a queued message, or a session switch could leave the sent text under the cursor).

## [0.3.19] - 2026-12-13

Follows FreeHand 0.1.5 (`c6cf586`).

### Fixed

- A newline typed inside a run was not counted in the run, so a block that arrived slower than the burst gap
  could not be taken out: its token was put at the start of the input and the whole text stayed under it - the
  blank rows above and below the token, cleared only by pressing Backspace.
- A block that arrives slower than a burst (a loaded console) is folded all the same, by its size, when the run
  ends; a line break that follows a character without a pause belongs to it, so it is not sent line by line.
- Text put back where it came from no longer gains a space: only a token gets one when it would run into the
  word before it.

## [0.3.18] - 2026-12-13

Follows FreeHand 0.1.5 (`c6cf586`).

### Fixed

- A paste that arrives while the cursor is moved is replaced whole. The paste now keeps writing where it was
  written, and it is only taken out of the input when the input still holds exactly what it wrote; before, moving
  the cursor mid-paste left pieces of the text around the placeholder.

## [0.3.18] - 2026-12-13

Follows FreeHand 0.1.5 (`c6cf586`).

### Fixed

- A paste the console types as keys is folded as soon as it holds a second line or forty characters, so a block
  that arrives in several batches becomes one `[Pasted text #N ...]` from the first batch on, and the later ones
  are added to that same token instead of being left beside it as loose text.
- A paste is taken out of the input by the place it was actually written, which is not always the cursor: a
  placeholder at the cursor moves an insert past it. Before, the head of a paste could stay in the box while the
  rest became the token.
- The paste keeps writing where it was written when the cursor is moved mid-paste, and it is only replaced when
  the input still holds exactly what it wrote, so a paste can no longer be cut mid-character or leave pieces
  around the placeholder (a frame panic that showed as a blank input box).

## [0.3.18] - 2026-12-13

Follows FreeHand 0.1.5 (`c6cf586`).

### Changed

- One rule decides what is folded, and it is the size of the box: more than twelve lines or twelve hundred
  characters become one `[Pasted text #N ...]`; anything shorter is shown as text, however it arrived. A few
  hundred characters typed or dictated stay editable in the box.
- A paste the console types as keys is held in memory instead of being written into the box and taken back out:
  it appears once, whole. A long one shows its token as soon as it crosses the rule, and the text grows behind it,
  so there is no wall of text and no "shrink" from raw text into a placeholder.

### Fixed

- The placeholder never runs into the word before it: a space is added when it would (`CHANGELOG.m [Pasted ...]`).
- The batch merge that joined a paste's parts is gone; it also swallowed typing that followed a paste within a
  second.

## [0.3.17] - 2026-12-13

Follows FreeHand 0.1.5 (`c6cf586`).

### Fixed

- Ctrl-C no longer ends the program on a second press, and it now stops a running turn the way FreeHand's does;
  with nothing running it still clears what is typed. Ctrl-D and `/quit` are the ways out.
- A paste that arrives while the cursor is moved no longer cuts the input at a guessed place: the run's text is
  taken out by the place it was written, and an input the person has edited around it is left alone. This was a
  panic in the frame, which showed as an input box that went blank with the cursor still in it.
- A paste that ends with the newline of its last line no longer leaves the cursor on an empty row under the text.

## [0.3.16] - 2026-12-13

Follows FreeHand 0.1.5 (`c6cf586`).

### Fixed

- A paste that became an attachment is finished: a second batch arriving right behind it no longer attaches the
  same picture twice.
- The paste key starts a fresh paste: a burst half collected before it does not leak into what the clipboard held.
- A file name that contains `]` no longer cuts its own `[File #N name]` token short.

## [0.3.15] - 2026-12-13

Follows FreeHand 0.1.5 (`c6cf586`).

### Fixed

- A short paste the console types as keys now goes through the session's own reading of it: a screenshot path
  becomes `[Image #1]`, a file becomes `[File #N name]`, and the path leaves the input box. Only long pastes
  reached the session before, so a pasted path stayed a path.
- A paste the console delivers in several batches is one paste again: a burst that starts right behind the last
  one continues its body and takes its text out of the input, instead of leaving the first batch as plain text
  with a placeholder after it. The quiet that ends a burst is now 250 ms, and an Enter up to 400 ms behind it is
  still its trailing newline.

## [0.3.14] - 2026-12-13

Follows FreeHand 0.1.5 (`c6cf586`).

### Fixed

- `Ctrl+V` with files copied in a file manager no longer pastes their bare names as a sentence: the clipboard's
  file list is read first. The images among them become `[Image #N]` attachments, and every other file stands in
  the input as one short `[File #N report.pdf]` token, the way a folded paste does; it expands to the file's path
  (quoted when it has a space) when the message is sent, so the model reads the file itself. Text and clipboard
  images are unchanged, and are tried when there are no files.
- A two-character IME commit no longer has the Enter that follows it taken as part of a paste: an Enter only
  belongs to a paste when the run holds a line break, a folded block, or forty characters.
- `Ctrl+V` while searching (Ctrl-F) types into the query instead of the message box.
- A base64 wall that is refused is no longer kept in memory as a paste nothing can expand, and a session switch
  drops a half-collected paste with the rest of the old session's state.

## [0.3.13] - 2026-12-13

Follows FreeHand 0.1.5 (`c6cf586`).

### Fixed

- A folded paste is named by what it holds from the moment it is folded to the moment it is sent: one long line
  reads `[Pasted text #N 4096 characters]` instead of turning into `+1 lines` when the paste settled.
- Image files pasted together are all attached, however the clipboard spells them: several quoted paths on one
  line, the way Windows' "Copy as path" writes them, as well as one path per line. A paste that is nothing but
  image paths becomes `[Image #1] [Image #2]` in the input; prose that mentions a picture is left alone.

## [0.3.12] - 2026-12-13

Follows FreeHand 0.1.5 (`c6cf586`).

### Changed

- The paste key is the first way text comes in: `Ctrl+V`, `Ctrl+Shift+V`, `Alt+V` and `Shift+Insert` read the
  clipboard directly, and the terminal's own paste event is taken as it arrives. The clipboard's files and images
  become attachments; its text becomes one paste. Over SSH the clipboard is left alone, because there it is the
  remote machine's, not the one the person copied from.
- One rule decides what is folded: more than four lines or six hundred characters stand in the input as one
  `[Pasted text #N +M lines]` token (`[Pasted text #N M characters]` for one long line). A paste is folded the
  moment it crosses that measure, so the box never grows past it, and from then on the text only grows in memory:
  one append per character, no buffer edit, no redraw and no suggestion per key. Ten kilobytes of a console
  typing a paste through as key events costs about four milliseconds.
- A paste is capped at 8 MB; past that the rest is not kept, and the input says so once.

### Fixed

- A console that types a paste through as key events no longer sends one message per line: Enter and Ctrl-J inside
  the paste are new lines of its text, and a newline that arrives in a batch of its own after the text settled is
  taken with the paste instead of sending it.

## [0.3.11] - 2026-12-11

Follows FreeHand 0.1.5 (`c6cf586`).

### Fixed

- A paste the Windows console hands over as key presses no longer sends the message line by line: the run of
  characters that arrives faster than a person types is collected as one paste, its line breaks (Enter, and the
  carriage return that arrives as Ctrl-J) are new lines of that text rather than sends, and a line break that
  follows the text in a batch of its own is taken with it. The box holds one `[Pasted text #N +M lines]` token
  instead of a wall of lines, and the model still receives the text whole.
- Pasted text is cleaned before it is kept: the terminal's escape runs, a carriage return per line and the other
  control bytes of terminal output are dropped, so pasting a program's output no longer carries its colour codes
  or progress-bar backspaces into the conversation.
- Image files pasted or dragged in together are all attached (one `[Image #N]` token each, up to the model's
  limit), and each attachment says briefly what it stands for and how large it is.

## [0.3.10] - 2026-12-11

Follows FreeHand 0.1.5 (`c6cf586`).

### Fixed

- A stream that carries only keep-alives no longer waits forever: a connection with pings or SSE comments gets four
  times the silent limit (`stream_idle_timeout_ms`), and once that passes without any reply data it is cut and
  retried, as a silent one is. The same watch covers SSE and the Responses WebSocket.
- `OPENAI_API_KEY` and `ANTHROPIC_API_KEY` are sent only to OpenAI's and Anthropic's own addresses. A config with an
  `api_base` of its own (a gateway, a proxy, a local server, any `openai-chat` service) sends no key unless
  `api_key_env` names one, so a key is never handed to a service it was not issued for. The 401 and "Not signed in"
  texts now say to name the variable with `--api-key-env`, `handfree models` follows the same rule, and saving a key
  for an address with no named variable is refused instead of writing it under the provider's own name.
- Chat Completions requests stay valid after a transcript edit: `input_text`, `output_text`, `input_image` and
  `image` parts are rewritten to `text` and `image_url` on send (with `cache_control` and `detail` kept), instead of
  the service rejecting the history.
- A 422 whose message names an edited message's content restores the last accepted transcript, as a 400 already did;
  a 422 can also drop a rejected image (a word-boundary match on image/vision/multimodal, or the gateway's own
  image-validation message), and a 200 stream that rejects a tool history is handled the same way.
- A turn stopped by Ctrl-C is tidied while the session lock is still held, so its save cannot land over a turn
  another process started meanwhile. The part of the reply already on screen stays in the transcript — in the
  terminal too, not only the page — and `!command` output shared with a session busy elsewhere is reported instead
  of written over that turn.

## [0.3.9] - 2026-12-10

Follows FreeHand 0.1.5 (`50ffa88`).

### Fixed

- Errors, warnings and the per-turn status wrap at spaces before the log's cell wrap cuts a word, so `context` or
  `cached` is no longer split across two rows on a narrow pane.

## [0.3.8] - 2026-12-10

Follows FreeHand 0.1.5 (`50ffa88`).

### Fixed

- `handfree web` refuses an unauthenticated request body before reading it, instead of allocating up to 64 MB
  per connection and only then answering 401.
- Ctrl-D quits from a picker and from Ctrl-F search as well as from the input, and a turn still running no longer
  makes the exit wait for it to unwind. `/quit` takes the same path.

### Changed

- `models.json` is rewritten only when a provider's list or its metadata changed. A check that finds the same list
  writes a tiny `models_stamp.json` and discards the parsed copy, instead of rewriting a megabyte every half hour.
- The parsed `models.json` is shared behind an `Arc`, so opening `/model` no longer clones the five-thousand-entry
  map.

## [0.3.7] - 2026-12-10

Follows FreeHand 0.1.5 (`50ffa88`).

### Changed

- A dim rule and a blank row now separate each user turn: the log is dense, and the purple dot alone was too
  easy to miss.

### Fixed

- A wrapped list item no longer comes out wider than the pane by the width of its marker: long inline code mixed
  with Chinese made the draw cut the last word in half (`context` became `cont`/`xt`).

## [0.3.6] - 2026-12-10

Follows FreeHand 0.1.5 (`50ffa88`).

### Changed

- Each finished turn leaves one dim status line in the log: turn, context against the window, cumulative in
  (cached) / out and the session's total cost. The footer no longer repeats that cost; `/usage` has the breakdown.
- A resumed session shows only its newest real messages: the harness's per-turn status notes and tool-call rows are
  no longer replayed, and a dim line says how many earlier messages were left out. The transcript and what the
  model sees are unchanged.

## [0.3.5] - 2026-12-10

Follows FreeHand 0.1.5 (`50ffa88`).

### Added

- Skills are collected from the global homes of the other agent tools too (`~/.agents`, `~/.claude`, `~/.codex`, and
  `CODEX_HOME`), and from `extra_skill_roots`. A name is listed once and the project's copy wins; `handfree skills`
  lists them all, `--all` shows the shadowed copies, and `--roots` shows the search order. The model's `<skills>`
  block carries the first 60 in priority order and says where the rest are.
- The input box scrolls inside a twelve-row window and follows the cursor, so text is no longer hidden past the
  twelfth row. Shift-Enter inserts a new line.
- Pasted text and images are drawn as accent-coloured placeholders, and a placeholder is never split across rows.

### Fixed

- `/new` starts a fresh session in the same window: the log is cleared, the context bar returns to zero and
  the current model/provider are carried over. It no longer tells you to quit and start `handfree` again.
- The model list in the provider/login flow uses the same cache, first-open wait and one-read context lookup as
  `/model`, instead of building a row per model with a file read behind it.
- A provider list that failed to load is not retried for a minute (it used to be asked again on every open and
  every session start), and the picker shows the last error instead of staying empty with no explanation.
- Up/Down move by the row drawn on the screen, soft wraps included, instead of only between hard line breaks;
  a long wrapped message is editable line by line again, and the column is kept across short rows.
- Ctrl-C is not swallowed by the screens that keep their own keys: in Ctrl-F search it leaves the search, in a
  picker it cancels, and while a clipboard packet is being read it consumes only the packet. The `C` and ETX
  spellings work there too.
- `/model` opens from the connection's own cached list, never the catalog's thousands of entries. The list is
  fetched at session start and refreshed in the background at most every 30 minutes, so a cached picker opens at
  once; a first open waits at most 250 ms for that fetch. `models.json` is parsed once per change and context
  windows come from that read, so a long gateway list builds instantly.
- Ctrl-C is accepted in every spelling a terminal hands over (`c` or `C` with Control, and the bare ETX
  character), and its message now appears in the input box rather than the footer, where a narrow screen could
  drop it. It clears the input without stopping a turn; Esc stops the turn.
- The screen borrows the visible log lines instead of cloning each one on every frame, and a scrollbar drag that
  stays inside the row the thumb already covers no longer repaints the screen.
- Dragging the log's scrollbar keeps the thumb under the pointer: the inverse of the thumb's integer mapping now
  rounds up, so the drawn position lands on the row the pointer asked for instead of a row behind it.
- `/` completion no longer clones every command and de-duplicates with a linear scan on each keystroke; it
  borrows the command list and returns prefix matches, then substring matches, each name once.
- `@` completion no longer copies the whole file index on every keystroke: the index is borrowed, its lowercase
  form is built once per refresh, and the folder list is collected through a set instead of a linear scan.
- The `/model` picker opens on the connection's cached model list and refreshes it every fifth open in a background
  thread, instead of waiting on `GET /models` before showing anything. A catalog sync keeps the cached lists.
- The input cursor no longer drifts from the text at a soft wrap: a row that filled exactly sent it back to the
  prompt's column. Layout and cursor now come from one function, and tabs are expanded to four spaces so their
  width matches what the terminal draws.
- Up/Down move between the input's own lines and keep the column; the wheel over the input (and Ctrl-P/Ctrl-N)
  still walks the history, so a long message is editable without losing history.

## [0.3.4] - 2026-12-09

Follows FreeHand 0.1.5 (`50ffa88`).

### Fixed

- Compaction is a last resort even when it is off: a turn that overflows is compacted at the window's edge instead
  of being lost, and the note says it was a fallback (FreeHand #215).
- A persistent MCP server whose child crashed ends its daemon, releases the socket before replying, and the next
  call starts a fresh one; a socket is only removed when it is still the one the caller saw (#437).
- A persistent MCP call passes its own timeout to the daemon, and an unreachable or unreadable answer is an
  `McpError` rather than a bare socket error (#189).
- A stale `index.lock` no longer disables undo: it is cleared under the repository's own lock, a timeout disables
  undo only until the next successful checkpoint (twice in a row, or a missing git, is final), and a case-only
  rename on a case-insensitive drive is restored rather than deleted (#442, #431).
- The TUI never writes control characters or private escape payloads (OSC/DCS/APC/PM/SOS, BEL, BS, CR) from the
  model or a command to the screen (#422).
- `send_reasoning` from `config.json` now reaches new sessions (#393).

### Known difference

- A mouse selection copies the log's lines as drawn; a line wrapped to the width stays a line break instead of
  joining the next one (FreeHand #229). The thread's gutter is left out, as there.

## [0.3.3] - 2026-12-09

### Added

- Capabilities are learned from what the provider and the catalog actually publish. The provider's model list now
  keeps `modalities.input`; the models.dev catalog sync stores it as `input_modalities` (it used to drop it); and a
  background refresh runs at most once a day, never blocking a command. `models.json` is therefore the local cache
  for a model released after this build.
- Model names match through the usual variants: exact, short name, case-insensitive, `:free`, date suffixes, `.` vs
  `-`, and size/version tokens (`235b`, `a22b`, `v2`). A word that changes capability (`mini`, `vision`) does not
  fuzzy-match.
- Resolution is cached in the agent and runs only at start and on a model switch; image decisions reuse it.

### Changed

- The built-in family table is gone. With no explicit override, provider entry, catalog entry or bundled metadata,
  a model stays `unknown`; it is allowed to try a native image, and a rejection falls back to the saved local file.

## [0.3.2] - 2026-12-09

### Added

- The model is told which inputs it accepts. A `<capabilities>` block in the system prompt names the current model,
  its provider, image formats and limits, and whether video is available. It is refreshed when the model changes,
  and a harness note repeats the new capabilities on the next turn.
- Capabilities come from what is actually known locally: an explicit override, the provider's own model list, the
  models.dev catalog synced into `models.json`, or bundled metadata. The catalog refreshes in the background at most
  once a day; a model name is matched exactly, by its short name, case-insensitively, and with `:free` or a date
  suffix. The built-in family table only ever guesses "yes"; without any data the model stays `unknown` and is
  allowed to try a native image, then fall back to the saved local file if the API rejects it.
- Images are sent as native image parts when the model accepts them. When it does not, the image is still stored
  and the message carries its local path, so the model can inspect it with bash (Pillow, tesseract, ffmpeg);
  the person may instead switch to a vision model. Local processing is always an option.
- `image_max_count` sets the per-message image limit (default 8); `model_options[model]` and `model_capabilities`
  can override a model's modalities and limits.

### Changed

- The terminal model picker shows whether each model takes images.

## [0.3.1] - 2026-12-09

### Fixed

- Ctrl-C stays a key when a terminal has the Kitty keyboard protocol left enabled by an earlier program.
  Unix now pushes and pops crossterm's `DISAMBIGUATE_ESCAPE_CODES`; Windows clears the inherited CSI-u and
  modifyOtherKeys state, which its console backend cannot parse. Before, Ctrl-C arrived as the literal text
  `[99;5u` and a running turn could not be interrupted.

### Added

- A terminal demo in both READMEs.

## [0.3.0] - 2026-12-09

This release follows FreeHand 0.1.4 (`114545c`).

### Security

- `handfree web` no longer keeps its token in a cookie. Cookies are shared by every port of a host, so any
  other server on `127.0.0.1` received the token. The page keeps it in this origin's storage and sends it in an
  `Authorization` header; images, PDFs, EventSource, downloads and the UI bootstrap use short-lived, path-scoped
  tickets. (FreeHand #289)
- `handfree doctor` shows `***` in place of a proxy's user name and password instead of printing them. (#276)
- `$FREEHAND_HOME` is created or tightened to 0700 on first use, so sessions, transcripts and traces are not
  readable by other local accounts.

### Fixed

- A second `handfree runtime` on a session another process is running leaves its files untouched and exits 2,
  instead of saving an empty transcript over the owner's. (FreeHand #290)
- Anthropic-compatible endpoints (DeepSeek and others) no longer answer HTTP 400 after a step with parallel tool
  calls: consecutive tool results go out in one message, while the transcript keeps one per result. (#311)
- ACP `session/load` waits for room in the output queue instead of dropping the rest of a long replay and closing
  the connection. (#346)
- An ACP prompt another process took before it was recorded is reported as `-32000` "not sent", so the client may
  resend it. (#391)
- A skill with `disable-model-invocation: true` (or `yes`/`1`) stays a slash command but is no longer listed in the
  model's `<skills>` block. (#190)
- The browser's math covers short formulas, `|` inside table math, `\mathbb` digits, wide accents, bare
  equation/align environments, array rules and the 0.1.4 command set. (#380)
- The browser's image preview steps through one reply's images, one message's attachments or the composer's
  images with buttons, Left/Right and a touch swipe. (#383, #386)
- `save_transcript` no longer records a hash and length for a transcript it could not write.
- Windows finds `handfree.exe` on PATH for the MCP note, and `doctor` reports the native clipboard.
- The self-kill guard also recognises `taskkill /FI`, `kill 0` and `kill $(pidof handfree)` forms.

### Changed

- The minimum Rust version is 1.88 (edition 2024 and the APIs the code uses).
