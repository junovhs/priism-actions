#!/usr/bin/env bash
# Rehearse a trusted, locked Node project in a disposable Linux workspace.
set -euo pipefail
if [[ $# -ne 2 ]]; then
  echo 'Usage: scripts/check-node-build.sh REPOSITORY REVISION' >&2
  exit 2
fi
repo=$(realpath "$1")
revision=$(git -C "$repo" rev-parse --verify --end-of-options "$2^{commit}")
node=$(realpath "$(command -v node)")
npm_root=$(dirname "$(dirname "$(realpath "$(command -v npm)")")")
test -f "$npm_root/bin/npm-cli.js"
umask 077
state="$HOME/.local/state/priism-actions"
mkdir -p "$state"
exec 9>"$state/job.lock"
flock -n 9 || { echo 'Another job is running.' >&2; exit 1; }
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
mkdir "$scratch/metadata" "$scratch/cache"
for file in package.json package-lock.json; do
  git -C "$repo" show "$revision:$file" >"$scratch/metadata/$file"
done
# Only the manifests go into the networked fetch. Reject unpinned sources
# before invoking npm. No project .npmrc, install hooks or personal cache.
python3 -I - "$scratch/metadata/package-lock.json" <<'PY'
import json, re, sys
with open(sys.argv[1]) as stream:
    lock = json.load(stream)
if lock.get("lockfileVersion") not in (2, 3) or "" not in lock.get("packages", {}):
    sys.exit("A version 2 or 3 npm lockfile is required.")
for path, package in lock["packages"].items():
    if path and not (package.get("resolved", "").startswith("https://registry.npmjs.org/")
                     and re.fullmatch(r"sha512-[A-Za-z0-9+/]{86}==", package.get("integrity", ""))):
        sys.exit("Every dependency needs a public npm registry URL and SHA-512 integrity.")
PY
git -C "$repo" archive --format=tar.gz --prefix=project/ "$revision" >"$scratch/input.tgz"
echo "Revision $revision"
npm_version=$(python3 -I -c 'import json, sys; print(json.load(open(sys.argv[1]))["version"])' "$npm_root/package.json")
echo "Node $("$node" --version), npm $npm_version"
# Match visible CPUs to the quota so parallel tools do not oversubscribe the task limit.
cpus=$(python3 -I -c 'import os; print(*sorted(os.sched_getaffinity(0))[:4])')
test_cpus=$(python3 -I -c 'import os; print(*sorted(os.sched_getaffinity(0))[:2], sep=",")')
isolate=(
  systemd-run --user --pipe --wait --quiet --collect
  -p "CPUAffinity=$cpus" -p RuntimeMaxSec=900 -p TasksMax=256 -p MemoryMax=4G -p MemorySwapMax=0 -p CPUQuota=400%
  /usr/bin/bwrap --die-with-parent --new-session --unshare-all --clearenv
  --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib64 /lib64
  --ro-bind "$node" /node/bin/node --ro-bind "$npm_root" /npm
  --symlink /npm/bin/npm-cli.js /node/bin/npm
  --setenv PATH /node/bin:/usr/bin --setenv HOME /tmp --setenv CI true
  --setenv npm_config_cache /cache --setenv npm_config_update_notifier false
  --proc /proc --dev /dev --tmpfs /tmp --tmpfs /work --chdir /work
)
echo 'Preparing dependencies'
"${isolate[@]}" --share-net --ro-bind /etc/resolv.conf /etc/resolv.conf \
  --ro-bind /etc/ssl/certs /etc/ssl/certs --ro-bind /etc/hosts /etc/hosts \
  --ro-bind /etc/nsswitch.conf /etc/nsswitch.conf \
  --ro-bind "$scratch/metadata" /metadata --bind "$scratch/cache" /cache \
  /bin/sh -ec 'cp /metadata/*.json .; npm ci --ignore-scripts --no-audit --no-fund' \
  </dev/null >"$scratch/fetch.log" 2>&1 || { echo 'Dependency preparation failed.' >&2; exit 1; }
echo "Prepared in ${SECONDS}s. Cache size $(du -sh "$scratch/cache" | cut -f1)"
# Stage reporting stays outside the project scripts' output.
"${isolate[@]}" --ro-bind "$scratch/input.tgz" /input.tgz \
  --ro-bind "$scratch/cache" /cache --setenv npm_config_offline true \
  /bin/bash -euc '
    tar xzf /input.tgz --strip-components=1 --no-same-owner
    stage() {
      local name=$1 start=$SECONDS
      shift
      if "$@" >/tmp/stage.log 2>&1; then
        echo "$name passed in $((SECONDS-start))s"
      else
        echo "$name failed. Remaining stages blocked." >&2
        exit 1
      fi
    }
    stage Install npm ci --offline --no-audit --no-fund
    stage Lint npm run lint
    stage Types npm run typecheck
    # The Node test runner sizes its process pool from available CPUs.
    # Keep room for the application under test and its child processes.
    stage Tests taskset -c "$1" npm test
    stage Build npm run build
  ' check-node-build "$test_cpus" </dev/null | tee "$scratch/results"
grep -q '^Build passed in [0-9][0-9]*s$' "$scratch/results" || {
  echo 'Build stopped before completion.' >&2
  exit 1
}
