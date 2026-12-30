#!/bin/bash
set -euo pipefail
npm ci --offline --cache /cache --no-audit --no-fund
wrangler=node_modules/.bin/wrangler
check() (
  set -e
  port=$1
  audit=$2
  shift 2
  "$wrangler" dev --local --ip 127.0.0.1 --port "$port" --persist-to "/tmp/state-$RANDOM" "$@" >/tmp/server.log 2>&1 &
  server=$!
  trap 'kill "$server" 2>/dev/null || true; wait "$server" || true' EXIT
  for i in {1..40}; do
    if curl -fsS "http://127.0.0.1:$port/" >/dev/null 2>&1; then
      node --experimental-strip-types "$audit"
      exit $?
    fi
    kill -0 "$server" 2>/dev/null || break
    sleep 1
  done
  tail -35 /tmp/server.log
  exit 1
)
case "$1" in
  app)
    npm run build
    "$wrangler" deploy --dry-run --config wrangler.unified.jsonc
    args=(--config wrangler.unified.jsonc)
    if [[ -d /pack ]]; then
      PRIISM_CONNECTORS_DIR=/pack npm run build
      args=(dist/priism-unified-worker.mjs --config wrangler.unified.jsonc)
    fi
    check 8926 scripts/audits/priism-core.mjs "${args[@]}"
    cp -r dist /output/
    ;;
  lab)
    export L=/output/lab
    export LAB_URL=http://127.0.0.1:8789/
    LAB_READ_HASH=$(printf '0%.0s' {1..64}) bash scripts/swarm-lab/phone/build.sh "$L"
    node --experimental-strip-types --test tests/keyboard-typing.test.mjs
    check 8789 scripts/swarm-lab/phone/check-phone.mjs --config "$L/wrangler.json" ||
      check 8789 scripts/swarm-lab/phone/check-phone.mjs --config "$L/wrangler.json"
    ;;
  *) exit 2 ;;
esac
