#!/bin/bash
# Regenerate tests/golden/* with the Python FreeHand reference, from the committed fixture home.
#   scripts/regen_golden.sh /path/to/venv/bin/freehand
# The fixture home is copied to a scratch directory so that @HOME@ in its session files can be replaced by the real
# path; the golden files keep @HOME@ and the tests substitute theirs.
set -euo pipefail
FREEHAND=${1:?usage: regen_golden.sh /path/to/freehand}
ROOT=$(cd "$(dirname "$0")/.." && pwd)
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
HOME_DIR=$WORK/home
cp -r "$ROOT/tests/fixtures/home" "$HOME_DIR"
mkdir -p "$WORK/empty"
python3 - "$HOME_DIR" <<'PY'
import os, pathlib, sys
home = pathlib.Path(sys.argv[1])
for p in (home / "sessions").rglob("*"):
    if p.is_file():
        try:
            text = p.read_text(encoding="utf-8")
        except UnicodeDecodeError:
            continue
        if "@HOME@" in text:
            p.write_text(text.replace("@HOME@", str(home)), encoding="utf-8")
for i, d in enumerate(sorted((home / "sessions").iterdir())):
    stamp = 1790000000 + 1000 * i
    for f in (d / ".state" / "meta.json", d / "session.json"):
        if f.exists():
            os.utime(f, (stamp, stamp))
PY
export FREEHAND_HOME=$HOME_DIR TZ=UTC HOME=$WORK/empty
mkdir -p "$ROOT/tests/golden"
mkdir -p "$HOME_DIR/work"
cd "$HOME_DIR/work"
gold() { # name args...
  local name=$1; shift
  "$FREEHAND" "$@" 2>&1 | sed "s|$HOME_DIR|@HOME@|g; s/Exported from [^ ]* [0-9.]* on [0-9: -]* ·/Exported from X on T ·/" > "$ROOT/tests/golden/$name.txt" || true
}
gold sessions-all sessions list --all
gold sessions-here sessions
gold sessions-limit sessions list --all --limit 2
gold stats stats --days 100000
gold stats-by-model stats --days 100000 --by-model
for id in $(ls "$HOME_DIR/sessions"); do
  gold "export-md-$id" sessions export "$id"
  gold "export-html-$id" sessions export "$id" --html
done
for id in $(ls "$HOME_DIR/trace"); do
  gold "trace-$id" trace "$id"
  gold "trace-verify-$id" trace "$id" --verify
  gold "trace-request-1-$id" trace "$id" --request 1
done
gold trace-missing-request trace 20261203-194749 --request 99
gold trace-no-match trace nope
