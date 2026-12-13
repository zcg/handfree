# Changelog

All notable changes to handfree are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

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
