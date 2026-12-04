#!/bin/bash
# Runs the same `mcp` and `skills` commands through Python freehand and tokencode, each with its own FREEHAND_HOME, and
# diffs the output. usage: FREEHAND=/path/to/venv/bin/freehand tests/differential/mcp_cmp.sh [path/to/tokencode]
set -u
REPO=$(cd "$(dirname "$0")/../.." && pwd)
TOKENCODE=$(realpath "${1:-$REPO/target/debug/tokencode}")
FH=${FREEHAND:?set FREEHAND to the freehand executable of the reference install}
FIX=$REPO/tests/fixtures/fake_mcp.py
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
export MY_SECRET=secret-1
run() { # tool home cmd...
  local tool=$1 home=$2; shift 2
  (cd "$WORK" && FREEHAND_HOME=$home "$tool" "$@" 2>&1); echo "[exit $?]"
}
script() {
  local tool=$1 home=$2
  mkdir -p "$home"
  run $tool $home mcp
  run $tool $home mcp add files --env 'FAKE_TOKEN=${MY_SECRET}' -- python3 $FIX
  run $tool $home mcp add p --persistent -- python3 $FIX
  run $tool $home mcp add both --url http://x -- cmd
  run $tool $home mcp add 'bad name' --url http://x
  run $tool $home mcp add u --url http://127.0.0.1:1/mcp --header 'A=B'
  run $tool $home mcp
  run $tool $home mcp tools files
  run $tool $home mcp tools files echo
  run $tool $home mcp tools files nope
  run $tool $home mcp tools files --json
  run $tool $home mcp call files echo '{"text": "hi"}'
  run $tool $home mcp call files fail
  run $tool $home mcp call files nope
  run $tool $home mcp call files echo '[1]'
  run $tool $home mcp call files echo '{bad'
  run $tool $home mcp tools u
  run $tool $home mcp tools nosuch
  run $tool $home mcp remove nosuch
  run $tool $home mcp call p echo '{"text":"persist"}'
  run $tool $home mcp tools p
  run $tool $home mcp remove u
  mkdir -p $home/skills/deploy && printf -- '---\nname: deploy\ndescription: ship it\n---\n' > $home/skills/deploy/SKILL.md
  run $tool $home skills
  cat $home/config.json
  for sock in $home/mcp/*.sock; do [ -S "$sock" ] && python3 - "$sock" <<'PY'
import socket,sys
s=socket.socket(socket.AF_UNIX); s.connect(sys.argv[1]); s.sendall(b'{"op":"stop"}\n'); s.recv(100)
PY
  done
}
script "$TOKENCODE" "$WORK/home" | sed "s#$WORK/home#HOME#g" > "$WORK/tokencode.txt"
rm -rf "$WORK/home"
script "$FH" "$WORK/home" | sed "s#$WORK/home#HOME#g" | sed 's#`freehand #`tokencode #g' > "$WORK/freehand.txt"
diff "$WORK/freehand.txt" "$WORK/tokencode.txt" && echo "IDENTICAL ($(grep -c '^\[exit' "$WORK/tokencode.txt") commands)"
