#!/bin/bash
# A Priism Actions adapter for Priism's Linux browser checks and release builds.
set -euo pipefail
umask 077
cd "$(dirname "$0")"
root=$PWD
kind=$1
sha=$2
base=$3
out=$4
pin=${5:-}
export PATH="$root/tools/bin:/usr/bin:/bin"
test "$(git -C source rev-parse --verify "$sha^{commit}")" = "$sha"
mkdir -p "$out"
scratch=$(mktemp -d "$root/state/build.XXXXXXXX")
trap 'rm -r -- "$scratch"' EXIT
mkdir "$scratch/project" "$scratch/meta"
git -C source archive "$sha" | tar -xf - -C "$scratch/project"
jail=(bwrap --die-with-parent --new-session --unshare-all --clearenv
  --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib64 /lib64
  --proc /proc --dev /dev --tmpfs /tmp --tmpfs /dev/shm
  --ro-bind /etc/hosts /etc/hosts --ro-bind /etc/fonts /etc/fonts
  --ro-bind /etc/nsswitch.conf /etc/nsswitch.conf --ro-bind /etc/ssl/certs /etc/ssl/certs
  --ro-bind "$root/tools" /tools
  --setenv PATH /tools/bin:/usr/bin --setenv HOME /tmp --setenv CI true
  --setenv GITHUB_SHA "$sha" --setenv WRANGLER_SEND_METRICS false
  --setenv WRANGLER_HIDE_BANNER true --setenv npm_config_update_notifier false
  --chdir /project)
if [[ $kind == review ]]; then
  mkdir "$scratch/project/.git"
  "${jail[@]}" --ro-bind "$scratch/project" /project --ro-bind "$root/source/.git" /project/.git \
    bash -ec 'node scripts/check-public.mjs "$1" "$2"
      node --experimental-strip-types --test tests/public-boundaries.test.mjs' review "$base" "$sha"
  exit
fi
# Only locked package data goes into the networked installation.
for f in package.json package-lock.json; do
  git -C source show "$sha:$f" > "$scratch/meta/$f"
done
python3 -I - "$scratch/meta/package-lock.json" <<'PY'
import json, re, sys
lock = json.load(open(sys.argv[1]))
if lock.get('lockfileVersion') not in (2,3) or '' not in lock.get('packages', {}):
    sys.exit('Missing lockfile')
for name, dep in lock['packages'].items():
    if name and not (dep.get('resolved','').startswith('https://registry.npmjs.org/') and
                     re.fullmatch(r'sha512-[A-Za-z0-9+/]{86}==', dep.get('integrity',''))):
        sys.exit('Unpinned dependency')
PY
mkdir -p "$root/state/npm"
"${jail[@]}" --share-net --ro-bind /etc/resolv.conf /etc/resolv.conf \
  --bind "$scratch/meta" /project --bind "$root/state/npm" /cache \
  npm ci --ignore-scripts --no-audit --no-fund --cache /cache --prefer-offline
jail+=(--bind "$scratch/project" /project --bind "$out" /output
  --ro-bind "$HOME/.cache/ms-playwright/chromium_headless_shell-1228" /browsers/chromium_headless_shell-1228
  --setenv PLAYWRIGHT_BROWSERS_PATH /browsers --setenv AUDIT_PLAYWRIGHT /tools/node_modules/playwright-core
  --ro-bind "$root/browser.sh" /browser.sh --ro-bind "$root/state/npm" /cache)
if [[ $kind == app && -n $pin ]]; then
  mkdir "$scratch/pack"
  git -C private archive "$pin" | tar -xf - -C "$scratch/pack"
  jail+=(--ro-bind "$scratch/pack" /pack)
fi
# Chromium excludes loopback from WebRTC. Give the isolated network its
# own interface. No packet can leave this namespace.
unshare -Urn bash -ec '
  /usr/sbin/ip link set lo up
  /usr/sbin/ip link add priism0 type dummy
  /usr/sbin/ip addr add 192.0.2.1/24 dev priism0
  /usr/sbin/ip link set priism0 up
  /usr/sbin/ip route add default dev priism0
  exec "$@"
' isolated "${jail[@]}" --share-net --cap-drop ALL bash /browser.sh "$kind"
