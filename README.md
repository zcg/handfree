# handfree

**A coding agent in one static binary — the Rust implementation of [`FreeHand`](https://github.com/microsoft/FreeHand).**

English · [简体中文](README.zh-CN.md)

> **Trust the "agent" you use; do not use the "agent" you doubt.**
>
> *用人不疑，疑人不用。用 "Agent" 不疑，疑 "Agent" 不用。*

handfree is a from-scratch Rust port of Microsoft's FreeHand agent harness: one loop that sends the
conversation to a model, runs the shell commands the model asks for, and appends the results. No Python
runtime, no virtualenv, no service to keep alive. A single release binary — about 6 MB on Windows with the page
embedded, about 3 MB statically linked on Linux — that starts in milliseconds and runs anywhere you can copy a
file to.

```
  ⢰⠋⢳       handfree v0.3.4
  ⢸ ⡼       Give the model a freehand!
  ⣼⠞⠁       auto/deepseek-v4.1-flash · high
  ⣠⠴⠚⣇⣠⠤⠖⠒⠂    D:\Projects\my-project
```

It tracks FreeHand 0.1.6 and the fixes after it through `e8dfbed`. The core harness, providers, sessions, browser page and ACP are ported; the Electron desktop app, the Copilot provider and model brand icons remain out of scope. The model is told which inputs it accepts; images go natively when supported, and otherwise stay local files the model can inspect.


![the handfree desktop window](docs/assets/gui.jpg)

![handfree in a terminal](docs/assets/readme-demo.jpg)

---

## Why this exists

FreeHand is a genuinely good design — a small harness that trusts the model with the context and gives it
exactly one tool — but it needs a Python environment to run. In a sandbox, a container, a CI job, or a
colleague's laptop, that is a tax you pay before the first token.

handfree removes the tax and keeps the design:

- **One binary, no runtime.** `cargo build --release` and copy it; no Python, no virtualenv, no service. Static
  musl builds for Linux land around 3 MB.
- **The same sessions.** It writes FreeHand's layout — `prompt.md`, `config.json`, `transcript.json`,
  `log/journal.jsonl`, `.state/meta.json` — so `freehand` and `handfree` continue each other's work.
- **Three interfaces, one core.** A full-screen terminal, a native desktop window, a browser page, ACP for
  editors, and a headless mode for scripts all drive the same loop — and the same session files, so a turn
  started in one continues in another.
- **Native where it runs.** On Windows it speaks PowerShell by default, uses job objects to kill process trees,
  reads clipboard images, and sets UTF-8 console code pages — no Git Bash required.

---

## Install

One line, no administrator rights, PATH configured for you:

```bash
# Linux and macOS
curl -fsSL https://raw.githubusercontent.com/zcg/handfree/main/scripts/install.sh | sh
```

```powershell
# Windows (PowerShell)
irm https://raw.githubusercontent.com/zcg/handfree/main/scripts/install.ps1 | iex
```

Open a new terminal afterwards and both `handfree` (the terminal, browser page and ACP) and `handfree-gui` (the
desktop window) are on your PATH — the installer fetches the core archive and the window archive, so one command
installs both. Each script reads the OS and the machine's architecture (x64 or arm64), picks the matching
archives, verifies each SHA-256 against the published `SHA256SUMS`, and installs them into a directory that is
**already on your PATH** when a writable one exists:
`~/.local/bin`, `~/bin`, `/usr/local/bin` or `/opt/homebrew/bin` on Linux and macOS; `~/.local/bin`,
`~/bin` or Rust's own `$CARGO_HOME/bin` (default `~/.cargo/bin`) on Windows. Rust's directory is tried
last on both, and only when the toolchain is actually installed. When none of them qualifies it installs under your profile —
`~/.local/bin`, or `%LOCALAPPDATA%\handfree\bin` — and adds that directory to your shell profile or user PATH inside
one marked block, so running the script again cannot duplicate it.

Both scripts install **the newest release**, from `releases/latest/download`, so there is no version to pick
and nothing to keep up to date by hand.

| | |
|---|---|
| `HANDFREE_PREFIX=…` | install somewhere else; the binary goes in `<prefix>/bin` |
| `HANDFREE_REPO=…` | install from a fork |
| `HANDFREE_NO_PATH=1` | leave your shell profile or user PATH alone |
| `HANDFREE_NO_GUI=1` | install only `handfree`, not the desktop window (`-NoGui` on Windows) |
| `HANDFREE_DRY_RUN=1` | print the chosen platform, directory and asset, then stop |

Prebuilt archives, two per platform — the core (`handfree`) and the desktop window (`handfree-gui`) are separate
downloads, so a server or a container can take just the core:

| Platform | Core | Desktop window |
|---|---|---|
| Linux x64 | `handfree-linux-x64.tar.gz` | `handfree-gui-linux-x64.tar.gz` |
| Linux arm64 | `handfree-linux-arm64.tar.gz` | `handfree-gui-linux-arm64.tar.gz` |
| macOS Apple silicon | `handfree-macos-arm64.tar.gz` | `handfree-gui-macos-arm64.tar.gz` |
| Windows x64 | `handfree-windows-x64.zip` | `handfree-gui-windows-x64.zip` |
| Windows arm64 | `handfree-windows-arm64.zip` | `handfree-gui-windows-arm64.zip` |

Every archive is a `cargo build --release` artifact (the window with `--features gui`) plus the licences, and each
release carries a `SHA256SUMS` file beside them. The installers install the window as well by default. Intel Macs
are not built: use the source build below.

### The desktop window

`handfree-gui` opens the native Fluent Design window; it drives the same `control::Controller` and session files
as the terminal and the browser page, so a turn started in one shows up in the others as it runs.

```powershell
handfree-gui            # Windows
```
```bash
handfree-gui            # Linux, macOS
```

The window needs a GPU-capable desktop session: Mica/Acrylic backdrops through DWM on Windows 11, Metal on macOS,
Wayland or X11 with Vulkan on Linux. On Linux the release build expects a desktop with the usual Wayland/X11
libraries (the CI job and `scripts/install.sh` do not install them for you); a headless box should use the
terminal or the browser page.

### From source

```bash
cargo install --path .                 # into ~/.cargo/bin
cargo build --release                  # or just build it and copy target/release/handfree
cargo zigbuild --release --target x86_64-unknown-linux-musl   # static, no OpenSSL
```

## First five minutes

```bash
handfree                      # interactive session in the terminal
handfree "explain this repo"  # same, with the task as its first message
handfree -p "run the tests"   # headless: activity on stderr, the reply on stdout
handfree web                  # browser interface, loopback only, token in the URL
handfree acp                  # ACP v1 over stdio, for editors
handfree runtime              # container mode: run the session laid out in $FREEHAND_SESSION
```

Then:

```
handfree login deepseek       # or openai, anthropic, openrouter, gemini, kimi, qwen, zai, xai, groq, mistral…
handfree status               # who is signed in, which keys exist, what new sessions use
handfree models               # what the provider lists, with context windows
handfree doctor               # offline environment and security self-check
```

Point it at anything, not just the built-in services:

```bash
handfree -p "task" \
  --provider openai-responses \
  --api-base http://127.0.0.1:8080/v1 \
  --model my-model
```

`--provider` takes `openai-responses`, `anthropic` or `openai-chat`; a local or LAN endpoint needs no key. You
can also declare it once as a connection — in `~/.handfree/config.json`, or in the interface with `/provider`
and Settings → Connections — and both interfaces see the same profile.

---

## What you get

### The terminal

A full-screen session: the reply streams in as Markdown, with code, tables and lists rendered as you read
them. While the model works an activity line shows what it is running.

| | |
|---|---|
| `Esc` | stop the turn at once — the interface never waits for the network |
| `Ctrl-C` | clear the input; twice quits |
| `Ctrl-V` | paste an image from the clipboard, or a file you dragged in |
| `Shift-Enter` | a new line in the input; `↑` `↓` move between its lines, keeping the column |
| `Ctrl-R` | history search; `Ctrl-P` `Ctrl-N` and the wheel over the input walk the history |
| `Ctrl-L` | redraw; the wheel over the log scrolls it, and the scrollbar drags |
| `/` | commands: `/model`, `/provider`, `/effort`, `/theme`, `/resume`, `/fork`, `/export`, `/copy`, `/context`, `/login`, `/logout`, `/mcp`, `/skills`, `/init`, `/review` |
| `@` | files from the project, from `git ls-files` |
| `!` `!!` | run a shell command yourself, without the model |
| `Esc` `Esc` | stop it, then clear the input (or put the last message back when it is empty) |
| `Ctrl-D` | quit at once |

### Skills

Skills come from the project (`.freehand/skills`, `.agents/skills`, `.claude/skills` and `.codex/skills`, in the
folder and at the repository root), the FreeHand home, and the global homes (`~/.agents`, `~/.claude`, `~/.codex`);
`extra_skill_roots` adds more. A name appears once, and the project's copy wins. `handfree skills` lists them, `--all`
shows the copies a project shadowed, and `--roots` shows where they were looked for.

A message you type while the model is working is delivered at its next step — and, where the service
implements `response.steer`, into the response that is already running.

### The browser page

```bash
handfree web --port 9000
```

It prints a URL with a one-time token; the page binds to loopback only and checks the token, the `Host` and the
`Origin` on every request. There you get sessions and their event stream, file previews, the workbench (files,
Git, terminals, settings, connections, skills, limits), and per-turn snapshots with undo, revert and rewind.

### The desktop window

```bash
cargo build --release --features gui --bin handfree-gui   # or: install the release, then `handfree-gui`
handfree-gui
```

A native Fluent Design window built with [`fluent-gpui-components`](https://github.com/zcg/fluent-gpui-components)
on GPUI (`gpui-fast`, pinned to the same revision as the component library; both come from GitHub, so a checkout
builds without a sibling folder). It drives the same `control::Controller` and session files as the terminal and
page, and the two stay in step: a turn started in the terminal shows up in the window as it runs.
Switching away from a running conversation leaves it working in the background, so several conversations can
run at once: the sidebar shows it as running, its finished turn notifies like the open one, and switching
back shows the reply as it streams.

- `NavigationView` sidebar: brand header, New conversation, Activity (running / failed / interrupted tabs),
  **Open folder…** (native folder picker) at the top, session search (`AutoSuggestBox`), pinned conversations,
  collapsible project groups (all collapsed / half open / all expanded; hover a collapsed icon for its name), and
  a status-tinted icon per session (green running, red failed, amber interrupted, pin, archive — each with a
  tooltip), an "Archived conversations" row that unfolds archived sessions, and the Settings footer.
- Conversation pane: streamed replies as Markdown blocks (headings, paragraphs, code panels, quotes, lists,
  tables, rules) with a copy button, collapsible Thinking / Tool rows that show command output, queued-message
  bubbles, a welcome hero when idle, and auto-scroll. Long histories render the latest 60 messages and grow by 60
  on demand; parsed Markdown is cached for the visible window only.
- Composer: the component library's multi-line `TextBox` (Enter sends, Ctrl+Enter queues, Shift+Enter newline) with
  IME support, an expand control that appears once the text outgrows the collapsed six lines, slash-command
  palette (`/new /model /effort /status /context /rename /fork /export /undo /copy /stop /theme /folder /mcp
  /skills /settings /pin /archive /help`, plus `/init`, `/review`, command files and skills), `@`
  project-file mentions with directory entries, a file picker behind `+`, Ctrl+V for clipboard images and large
  pasted text folded into a clickable chip with a preview overlay, and model / reasoning-effort pickers in the
  card. Attachments: images and text files by content, other files by path.
- Settings centre with grouped navigation (General, Appearance, Shortcuts, Models, Connections, Context, MCP
  servers, Skills, Usage, Workspaces, Trash, About), backed by the same workbench actions as the browser page:
  theme / accent / backdrop material / motion / language (follows the Windows UI language, switchable between
  System, English and 中文), configured connections listed above a scrollable template grid (including a Custom
  compatible service preset and API-format selector), compaction, MCP add/check/remove, skill import / edit, usage
  estimates, folder switcher and Trash restore / purge.
- A native turn notification: when a turn ends while the window is in the background, the system shows it
  (toast and sound on Windows; `osascript` / `notify-send` on macOS and Linux), with a bell-only and an off
  setting in Settings → General.

The window keeps conversations and Settings; the file browser, checkpoint diff and PTY shell it used to carry
were removed in 0.4.0, because the browser page's workbench does that work properly and the window's copies were
not worth their weight. The default build (`cargo build`) still compiles only the terminal + browser + ACP core;
GPUI and the component library are pulled in only with `--features gui`, and both are pinned by `rev` in
`Cargo.toml` so every machine builds the same tree. On Windows the executable embeds its icon
(`assets/handfree.ico` via `build.rs`) and is built as a GUI subsystem binary in release.

### The headless mode

```bash
handfree -p "task" --json     # one JSON event per line, ending with a result line
handfree -c -p "next"         # continue the latest session in this directory
handfree resume              # this folder's sessions: when, turns, what it was about; --all for every folder
handfree --resume ID -p "…"   # by ID prefix; --fork continues in a copy
handfree -p - < task.md       # the task from stdin
```

Exit codes, stdout and the JSON event stream are the same shape FreeHand produces, which is what makes the
differential harness possible.

### Editors

`handfree acp` speaks ACP v1 over stdio: sessions are created and loaded, prompts run in their own thread and
stream back as `session/update`, images and cancellation work, and the MCP servers an editor hands over are
configured for the session.

---

## Windows, without a POSIX shell

Windows is a first-class target, not a compatibility mode.

- **The shell is configurable and defaults to PowerShell.** `"shell": "pwsh"` in `~/.handfree/config.json`
  selects `pwsh`, `powershell`, `bash` or `cmd`; the system prompt, the tool description and the environment
  block all follow it, so the model is told to write PowerShell when that is what runs the command.
- **Process trees die properly.** Each spawned command joins a job object with kill-on-close, so a cancelled
  turn takes its grandchildren with it — no `taskkill`, no orphaned servers.
- **Files stay private.** Session and credential files are created with an ACL for the current user only,
  including on paths past `MAX_PATH`.
- **The console behaves.** UTF-8 code pages, bracketed paste, and a Qt/Kitty paste-event mode that is disabled
  on entry so a terminal can never type its own protocol into your input line.

## Compatible with FreeHand

handfree keeps its sessions where FreeHand does — `$FREEHAND_HOME/sessions/`, defaulting to `~/.freehand` —
with the same files written the same way: `prompt.md`, `config.json`, `transcript.json`, `log/journal.jsonl`,
`.state/meta.json`, and the call trace beside them. `freehand` and `handfree` continue each other's sessions,
and FreeHand's trace reader rebuilds every request handfree recorded. Nothing is moved or migrated: sharing the
home *is* the compatibility.

- the same `config.json` keys, connection profiles, trusted folders, hooks, skills and MCP server list;
- the same `auth.json`, so a ChatGPT sign-in is refreshed by whichever of the two finds it due;
- ACP v1 on both sides, so either can be the agent an editor runs;
- FreeHand's system prompt with one sentence added: the tool is called `bash` on every platform, and the
  prompt says which shell the command really runs in, so the model writes PowerShell, bash or `cmd` syntax
  to match.

`FREEHAND_HOME` wins when it is set; `HANDFREE_HOME` is an alias for a machine that wants the two apart. With
neither set, both programs use `~/.freehand`.

---

## How it is built

| Layer | Where | What it does |
|---|---|---|
| Loop | `src/agent/` | the turn loop, stop conditions, retries and backoff, the HTTP 400 repairs, notes, journal, call trace, session lock |
| Providers | `src/providers/` | OpenAI Responses (HTTP+SSE and a steerable WebSocket mode), Anthropic Messages, OpenAI-compatible Chat Completions, and the transcript converter between them |
| Disk | `src/session.rs`, `settings.rs`, `home.rs`, `calltrace.rs` | FreeHand's on-disk format, byte for byte |
| Terminal | `src/tui/` | the crossterm interface: Markdown, completion, pickers, images, scrollback; `vte` control filtering, colour-depth negotiation, OSC 11 auto-theme, row diffing, logical-line search |
| Desktop (optional) | `src/gui/`, `src/gui_bin.rs` | the Fluent/GPUI window behind `--features gui`; drives the same `Controller` and session files |
| Browser | `src/server.rs`, `control.rs`, `workbench.rs`, `web/` | a hand-written HTTP/1.1 server on loopback, its JSON API, and the page |
| Editor | `src/acp.rs`, `acp_mcp.rs` | ACP v1 over stdio |
| Platform | `src/platform/` | files, pipes, process trees, console, clipboard, ACLs, time — `windows-sys` on Windows, `libc` elsewhere |
| Around it | `snapshots.rs`, `gitflow.rs`, `terminals.rs`, `mcp.rs`, `compaction.rs`, `hooks.rs`, `pricing.rs`, `export.rs` | per-turn snapshots, the workbench, MCP, compaction, hooks, prices, export |

Three provider protocols, no SDKs: every request is HTTP and SSE built from the same shapes FreeHand sends,
which is why the differential harness can compare them request for request.

## Verifying against FreeHand

```bash
cargo test                                    # unit, plus fake MCP/auth/model servers and golden output
cargo test --features syntax                  # the optional syntect highlighting as well
cargo check --features gui --bin handfree-gui # the optional desktop window (needs the sibling component library)
cargo zigbuild --target x86_64-unknown-linux-gnu --tests   # type-checks the Unix half from Windows
python3 scripts/bench.py --bin target/release/handfree.exe --trials 7  # version/new/resume/export median+peak RSS
python3 tests/differential/diff.py --freehand PATH/TO/FreeHand --python PATH/TO/venv/bin/python \
                                   --handfree target/debug/handfree
```

`diff.py` runs both implementations against the same scripted model API — FreeHand's own fakes — and compares
every request, the transcript, `meta.json`, the journal, the exit code, stdout and the `--json` events, then
continues sessions across the two and verifies handfree's call trace with FreeHand's reader.

The differential harness drives the headless loop. The terminal, the page and the ACP agent are covered by
unit tests for the pieces they share with it.

## Not ported

- Model brand icons in the page; `/api/model-icons` answers none.
- The Electron desktop app (`desktop/`): replaced by the optional native Fluent/GPUI window (`--features gui`),
  which is a chat-first MVP rather than a full clone of the Electron workbench.
- FreeHand's `integrations/harbor.py` benchmark adapter; `scripts/bench.py` measures the CLI locally instead.
- The Copilot provider: it is a vendor bridge around a private SDK, and the three protocols above cover the
  services people actually point this at.
- File undo and rewind are the page's; in the terminal, `Esc Esc` clears the input, or puts the last message back
  when it is empty.

`PORTING.tsv` lists every FreeHand module with its status and what is left out.

## License and credit

MIT. See `LICENSE`; `NOTICE` records what is derived from FreeHand, and `LICENSE-FreeHand` keeps the
original MIT text.

handfree is an independent reimplementation of **[FreeHand](https://github.com/microsoft/FreeHand)** by
**Microsoft Corporation** and its authors. The design — one loop, one tool, the model owns its context — is
theirs, as are `src/prompt.md`, the on-disk session format, the golden outputs under `tests/golden/` and the
prices table; their MIT license is kept unchanged in `LICENSE-FreeHand`. Thank you for publishing a harness
that is small enough to understand and good enough to want in another language.

The Rust implementation, the terminal interface, the browser page, the Windows platform layer and the
differential harness are this project's own work.
