# TokenCode

A terminal coding agent in Rust: one loop that sends the conversation to the model, runs the `bash` tool calls it
makes, and appends the results. It is the Rust implementation of Microsoft's
[FreeHand](https://github.com/microsoft/FreeHand) (MIT) and builds to one static binary of about 3 MB, so a sandbox needs no Python to run it.

TokenCode runs headless (`tokencode -p`), as an interactive session in the terminal (`tokencode`), as a page in a
browser (`tokencode web`), and as an agent for editors over ACP (`tokencode acp`). Not ported yet: the Copilot
provider, pushing a message into a response that is already streaming (a message typed meanwhile waits: the terminal
delivers it before the model's next step, the browser page runs it as the next turn), model brand icons in the page,
and the Electron desktop app. `PORTING.tsv` has the status of every FreeHand module.

```
tokencode                           # a new interactive session, on the whole screen
tokencode "task"                    # the same, with the task as its first message
tokencode -p "task"                 # a new session; activity on stderr, the final reply on stdout
tokencode -p "task" --json          # one JSON event per line on stdout, ending with a result line
tokencode -c -p "next"              # the next message of the latest session started in this directory
tokencode --resume ID -p "next"     # ... of a session by ID prefix; add --fork to go on in a copy
tokencode web [--port PORT]         # the interface in a browser window, served to this machine only
tokencode acp                       # ACP v1 over stdio, for editors and other ACP clients
tokencode runtime                   # container mode: run the session laid out in $FREEHAND_SESSION
```

`--model`, `--effort`, `--provider {openai-responses,anthropic,openai-chat}`, `--api-base` and `--api-key-env` work
as in `freehand`, and `-p -` reads the task from stdin. The commands around a session work as in `freehand` too, and
each takes `--help`:

```
tokencode login [SERVICE]           # sign in with ChatGPT, or save an API key (openai, anthropic, openrouter, ...)
tokencode logout [SERVICE]          # sign out (revoking the refresh token), or forget a saved key
tokencode status                    # who is signed in, which keys there are, what new sessions use
tokencode models [--sync]           # the models the provider lists; --sync takes prices and windows from a catalog
tokencode sessions [list|export|rm] # sessions here (--all for every one); export as Markdown or --html
tokencode trace [ID] [--verify]     # a session's model calls rebuilt from its call trace
tokencode stats [--by-model]        # token use and its cost at API prices (FreeHand, Codex, Claude Code)
tokencode mcp [list|add|remove|tools|call]
tokencode skills                    # the skills a session started here is told about
tokencode doctor                    # offline environment and security self-check (no API calls)
tokencode gc [--days DAYS]          # reclaim disk space under ~/.freehand (old trash, orphan traces, snapshots)
tokencode update                    # upgrade with the tool that installed it (uv, pipx or pip)
tokencode check [SERVICE]           # live check of a provider or the sign-in with a tiny agent run
```

## Compatible with FreeHand

`tokencode` keeps its sessions where FreeHand does, in `$FREEHAND_HOME/sessions/` (default `~/.freehand`), with the same
files written the same way: `prompt.md`, `config.json`, `session.json`, `transcript.json`, `log/journal.jsonl`,
`.state/meta.json`, and the call trace in `$FREEHAND_HOME/trace/`. `freehand` and `tokencode` continue each other's
sessions, and FreeHand's trace reader rebuilds every request `tokencode` recorded. Both speak ACP v1, so either can be
the agent an editor runs. Both read the same `config.json` settings, connection profiles, trusted folders, hooks, skills
and MCP server list, and share the sign-in and saved keys in `auth.json` (a ChatGPT token is refreshed by whichever of
the two finds it due). Messages that point at a command name `tokencode` (`tokencode login`) where FreeHand's name
`freehand`.

## What is ported

- The runtime loop with every stop condition (max turns, max cost, context full, refusal, usage limit, three empty
  replies), retries and backoff at the request, stream and connection layers, the HTTP 400 repairs (unpaired tool
  calls, rejected images, rejected reasoning, a rejected transcript edit reverted to the last accepted one), harness
  notes and the status line, the journal, the session lock, and Ctrl-C.
- The three providers over HTTP and server-sent events: OpenAI Responses, Anthropic Messages (spoken directly, the
  way the official SDK's streaming helper does) and OpenAI-compatible Chat Completions, with their vendor quirks.
- Compaction, the call trace, progress reminders, the shell environment policy, user hooks (`on_session_start`,
  `pre_bash`, `post_bash`, `post_turn`), pricing and cost, and the plan limits a page can show.
- The context of a session's first message: environment, `AGENTS.md` files, skills, MCP servers, folder trust.
- The interactive terminal (FreeHand's `tui.py` and `ui.py`'s `Interactive`): the live thread while the model works,
  the input between two rules, `/` commands (the program's, yours, the skills), `@` files, `!` and `!!` shell commands,
  history search, `$EDITOR`, pasted images, the model and effort pickers, Markdown, the context meter,
  scrollback and search, and Esc Esc to put the last message back.
- The browser page and its server (FreeHand's `ui.py`, `server.py`, `control.py`, `workbench.py`, `snapshots.py`,
  `gitflow.py` and `terminals.py`): `tokencode web` serves the page and a JSON API over loopback behind a token, with
  a stream of events per session, images and files, file previews and a separate preview origin for documents, the
  workbench (files, Git, terminals, settings, connections, skills, limits), and per-turn file snapshots with undo and
  rewind.
- ACP v1 (`tokencode acp`): sessions created and loaded, prompts run in a thread of their own and mirrored to the
  client, images, cancellation, and the MCP servers a client hands the session.
- The MCP client over stdio and streamable HTTP, with persistent stdio servers kept by a background daemon on a
  0600 Unix socket (a named pipe on Windows); user commands: yours, the project's, the skills, `/init` and `/review`.
- Sign-in with ChatGPT (PKCE with a loopback callback, refresh, revoke) and saved API keys, connection profiles,
  the model cache and catalog sync, session export to Markdown and HTML, the call-trace reader, usage stats, and the
  `doctor`, `gc`, `update` and `check` commands.

## What is not ported

- Pushing a message into a response that is already streaming (`runtime/wsclient.py`): a message typed during a
  turn becomes a user message before the model's next step in the terminal (handed back to the input if the turn
  ends first), and a turn of its own in the browser page.
- The next question to offer you: FreeHand's `suggestions.py` is ported as a library (`src/suggestions.rs`) but no
  interface asks it yet; the browser page also has no `!command` shell.
- Model brand icons in the browser page: `/api/model-icons` answers none.
- File undo and rewind are the browser page's; the terminal's `/undo` and Esc Esc put the last message back.
- The Electron desktop app (`desktop/`), and FreeHand's `integrations/harbor.py`, a benchmark adapter that is not
  planned.

`PORTING.tsv` lists every FreeHand module with its status and what is left out.

## Verifying against FreeHand

`tests/differential/diff.py` runs FreeHand and `tokencode` against the same scripted model API (FreeHand's own fakes)
and compares every request, the transcript, `meta.json`, the journal, the exit code, stdout and the `--json`
events; it also continues sessions across the two and checks `tokencode`'s call trace with FreeHand's reader. One
scenario runs `tokencode` alone through every command family: a skill and an MCP server in the first message, a tool
call through `tokencode mcp call`, then `sessions`, `trace --verify` and `stats` on that session.

The differential harness drives the headless loop. The terminal, the browser page and the ACP agent are not
in it; only the pieces they share with it (sessions, MCP, auth, terminals, user commands, settings) have unit tests.

```
cargo build && cargo test      # unit tests, plus tokencode against fake MCP, auth and model servers and golden output
python3 tests/differential/diff.py --freehand PATH/TO/FreeHand --python PATH/TO/venv/bin/python --tokencode target/debug/tokencode
FREEHAND=PATH/TO/venv/bin/freehand tests/differential/mcp_cmp.sh   # mcp and skills output, command by command
scripts/regen_golden.sh PATH/TO/venv/bin/freehand && git diff tests/golden   # goldens still FreeHand's
python3 scripts/gen_pricing.py --check                             # the price table still FreeHand's
```

The Python must have FreeHand installed (`uv pip install -e PATH/TO/FreeHand`).

## Build

```
cargo build --release
cargo zigbuild --release --target aarch64-unknown-linux-musl   # static, no OpenSSL: about 2.7 MB
cargo zigbuild --release --target x86_64-unknown-linux-musl    # about 3.1 MB
```

## License

MIT, see `LICENSE`. TokenCode is derived from FreeHand, © Microsoft Corporation, whose MIT license is kept in
`LICENSE-FreeHand`; `src/prompt.md` is FreeHand's system prompt, unchanged.
