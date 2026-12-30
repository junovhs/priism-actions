#!/bin/bash
# Update a provisioned host from a reviewed checkout. Leave credentials and state alone.
set -euo pipefail
umask 077
cd "$(dirname "$0")"
root="$HOME/.local/share/priism-actions/priism"
units="$HOME/.config/systemd/user"
service=priism-actions-priism
case "${1:-}" in
  --check) check=true ;;
  "") check=false ;;
  *) echo "Usage: $0 [--check]" >&2; exit 2 ;;
esac

for dir in state logs tools/bin source/.git private/.git; do
  test -d "$root/$dir" || { echo "Missing worker directory $dir" >&2; exit 1; }
done
for file in tools/package.json tools/package-lock.json; do
  cmp "$file" "$root/$file" || { echo 'Update the locked worker tools first.' >&2; exit 1; }
done
if ! "$check"; then
  exec 9>>"$root/state/lock"
  flock -n 9 || { echo 'Worker busy. Wait for the current run.' >&2; exit 1; }
fi

sync_file() {
  local source=$1 target=$2 mode=$3
  if "$check"; then
    cmp "$source" "$target"
  else
    install -m "$mode" "$source" "$target.new"
    mv "$target.new" "$target"
  fi
}
for file in pipeline.py release.py browser.sh verify.sh lab.json; do
  sync_file "$file" "$root/$file" 600
done
for file in control.py check-node-build.sh; do
  sync_file "$file" "$root/$file" 700
done
sync_file app.jsonc "$root/app.jsonc" 600
for type in service timer; do
  sync_file "$service.$type" "$units/$service.$type" 600
done
if "$check"; then
  echo "Worker code, configuration, tool manifests and systemd units match."
else
  systemctl --user daemon-reload
  echo "Updated worker files. Timer enablement preserved."
fi
