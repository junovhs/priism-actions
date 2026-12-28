#!/usr/bin/env bash
# Exercise real storage failures on a disposable Linux filesystem.
set -euo pipefail
binary=$(realpath "${1:-src-tauri/target/release/priism-actions}")
test -x "$binary" || { echo 'Build the runner or provide its path.' >&2; exit 1; }
dir=$(mktemp -d)
trap 'rmdir "$dir"' EXIT
env -i PATH=/usr/sbin:/usr/bin:/bin HOME="$dir" LC_ALL=C \
  unshare --user --map-root-user --mount --net --propagation private \
  bash -euo pipefail -s -- "$binary" <<'TEST'
mount -t tmpfs -o size=1M tmpfs "$HOME"
state="$HOME/.local/state/priism-actions"
mkdir -p "$state"
cd "$state"
echo '{"scope":"demo","identity":"demo/1","level":0}' >config.json
echo '{"identity":"demo/1","scope":"demo","items":{},"history":[],"last":1,"error":"","active":"","next":0}' >board.json
cp board.json old

# Cap the write even though the private mount should fill first.
if dd if=/dev/zero of=fill bs=4096 count=260 status=none 2>/dev/null; then
  echo 'Expected the private filesystem to fill.' >&2
  exit 1
fi
if msg=$(timeout 5 "$1" --worker 2>&1); then exit 1; fi
echo "$msg"
grep -q 'Cannot save board.json: No space left' <<<"$msg"
cmp old board.json

rm fill
echo '{' >board.json
if msg=$(timeout 5 "$1" --worker 2>&1); then exit 1; fi
echo "$msg"
grep -q 'Cannot read board.json' <<<"$msg"
test "$(cat board.json)" = '{'
echo 'Full and corrupt storage checks passed.'
TEST
