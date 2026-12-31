# Rules for coding agents in this repository

HandFree is a Rust port of Microsoft's Python FreeHand (`../FreeHand`), kept in sync with it. This file is read by
coding agents working in this repository.

## Versioning and releases (IMPORTANT)

- **Default is a patch bump only**: `0.5.2` → `0.5.3`. Never bump the minor (`0.5.x` → `0.6.0`) or the major
  (`1.0.0`) version unless the user explicitly approves that exact higher version first.
- If you think a change deserves a minor or major bump, stop and ask the user before editing any version number.
  If the user does not approve (or says nothing), bump the patch number only. "It is a big change" is not a reason
  to bump higher on your own.
- The version is bumped once per release, not in feature commits.
- A version lives in several places and they must all match: `version` in `Cargo.toml`, the top `## [x.y.z] - date`
  section of `CHANGELOG.md`, the git tag `vX.Y.Z`, and what `handfree --version` prints. `Cargo.lock` is updated by
  cargo after the bump.
- Never change or force-push a tag or release that was already published. If a version was bumped too high by
  mistake before release, amend it back down (e.g. `0.6.0` → `0.5.2`) and rebuild so the local binary reports the
  same version as the tag.
- Do not push, tag or create a GitHub release unless the user asks.

## Build, test and lint

```bash
cargo build --locked --all-targets
cargo test --locked --bin handfree
cargo clippy --locked --all-targets -- -D warnings
cargo fmt --all --check
node tests/web_math.js
cargo build --locked --features gui --bin handfree-gui   # optional desktop window
cargo test --locked --features gui --lib
cargo clippy --locked --features gui --all-targets -- -D warnings
```

## Layout and porting rules

- Upstream Python source is `../FreeHand` (git clone of `microsoft/FreeHand`). `PORTING.tsv` maps every upstream
  module to its Rust counterpart and records status (`done`, `partial`, `not planned`, `todo`) with reasons.
- When syncing upstream commits, update `PORTING.tsv`, `docs/upstream-gaps.md`, `CHANGELOG.md` and READMEs to match
  what was actually ported; do not leave claims that contradict the code.
- A behaviour change comes with a test. Never call a real model API from a test.
- Keep module boundaries as they are (`src/lib.rs` is the UI-neutral core shared by CLI, TUI, page, ACP and GUI).
- Commit each verified feature separately; leave unrelated changes alone.
