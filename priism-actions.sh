# Offline smoke check for this repository.
set -eu
test -s src-tauri/src/main.rs
test -s src/main.tsx
sh -n src-tauri/src/job.sh
python3 -I -c 'import json; assert json.load(open("package.json"))["name"] == "priism-actions"'
echo "Desktop sources and job script checked."
