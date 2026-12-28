#!/usr/bin/env bash
# Local Linux integration tests. No external dependencies in the fixture.
set -euo pipefail
check=$(realpath "$(dirname "$0")/check-node-build.sh")
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
export HOME="$tmp/home" TMPDIR="$tmp/scratch"
mkdir "$HOME" "$TMPDIR"
git init -q "$tmp/project"
cd "$tmp/project"
git config user.email fixture@example.invalid
git config user.name Fixture
cat >package-lock.json <<'JSON'
{"name":"fixture","version":"1.0.0","lockfileVersion":3,"packages":{"":{"name":"fixture","version":"1.0.0"}}}
JSON
cat >package.json <<'JSON'
{"name":"fixture","version":"1.0.0","scripts":{
  "postinstall":"bash check.sh Install","lint":"bash check.sh Lint",
  "typecheck":"bash check.sh Types","test":"bash check.sh Tests","build":"bash check.sh Build"
}}
JSON
cat >check.sh <<'SH'
set -eu
test -z "${RUNNER_TEST_SECRET:-}"
test ! -e /home
test ! -e /metadata
test "$HOME" = /tmp
test -z "$(awk 'NR>1 {print $1}' /proc/net/route)"
if touch /cache/poison 2>/dev/null; then exit 1; fi
echo "fixture output hidden"
test "$1" != "$(cat failure)"
SH
export RUNNER_TEST_SECRET=synthetic
stages=(Install Lint Types Tests Build)
for failure in none "${stages[@]}"; do
  echo "$failure" >failure
  git add .
  git commit -qm "Fail $failure"
  echo "Build" >failure # The worktree must not affect the pinned revision.
  status=0
  "$check" . HEAD >"$tmp/results" 2>&1 || status=$?
  cat "$tmp/results"
  if grep -q 'fixture output hidden' "$tmp/results"; then exit 1; fi
  test -z "$(ls -A "$TMPDIR")"
  expected=0
  for stage in "${stages[@]}"; do
    if [[ $stage == "$failure" ]]; then
      grep -q "^$stage failed" "$tmp/results"
      expected=1
    elif (( expected )); then
      if grep -q "^$stage " "$tmp/results"; then exit 1; fi
    else
      grep -q "^$stage passed" "$tmp/results"
    fi
  done
  test "$status" = "$expected"
done
# Reject a malformed integrity value before any dependency fetch.
cat >package-lock.json <<'JSON'
{"lockfileVersion":3,"packages":{"":{},"node_modules/demo":{"resolved":"https://registry.npmjs.org/demo","integrity":"sha512-invalid"}}}
JSON
git add package-lock.json
git commit -qm "Malformed integrity"
if "$check" . HEAD >"$tmp/results" 2>&1; then exit 1; fi
grep -q 'SHA-512 integrity' "$tmp/results"
test -z "$(ls -A "$TMPDIR")"
echo 'All build rehearsal checks passed.'
