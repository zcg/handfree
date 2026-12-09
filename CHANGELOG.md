# Changelog

All notable changes to handfree are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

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
