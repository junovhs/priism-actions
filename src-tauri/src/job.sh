exec 2>&1
tar xzf /input.tgz --strip-components=1 --no-same-owner
echo "Source unpacked in temporary storage."
if test "$1" = trusted && test -f priism-actions.sh; then
  echo "Running priism-actions.sh"
  exec /bin/sh -e ./priism-actions.sh
fi
echo "Built-in checks only. No project script executed."
echo "Source contains $(find . -type f | wc -l) files."
test -n "$(find . -type f -print -quit)"
find . -type f -name '*.sh' -exec /bin/bash -c 'for f; do bash -n "$f" || exit 1; done' sh {} +
python3 -I -c 'import json,pathlib
files=list(pathlib.Path(".").rglob("*.json"))
for p in files: json.loads(p.read_bytes())
print("Checked shell scripts and",len(files),"JSON files.")'
