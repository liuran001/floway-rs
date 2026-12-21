#!/usr/bin/env bash
# Starts a built binary against a scratch data directory and checks the served
# surface. Usage: scripts/smoke.sh <path-to-floway-binary>
set -euo pipefail
bin=$(realpath "$1")
work=$(mktemp -d)
trap 'kill "$pid" 2>/dev/null || true; rm -rf "$work"' EXIT
cd "$work"

"$bin" version
PORT=18788 "$bin" serve > stdout.log 2> stderr.log &
pid=$!
for _ in $(seq 50); do grep -q "listening" stdout.log 2>/dev/null && break; sleep 0.2; done
cat stdout.log

check() { # name expected-status curl-args...
  local name=$1 want=$2; shift 2
  local got; got=$(curl -s -o body -D headers -w '%{http_code}' "$@")
  [ "$got" = "$want" ] || { echo "FAIL $name: status $got, want $want"; cat headers; exit 1; }
  echo "ok   $name ($got)"
}
base=http://127.0.0.1:18788
check health 200 "$base/api/health";            grep -qx '{"status":"ok","service":"floway"}' body
check favicon 204 "$base/favicon.ico"
check spa-index 200 "$base/";                    grep -qi '<!doctype html' body
check spa-history 200 "$base/settings/users";    grep -qi 'cache-control: no-cache' headers
asset=$(grep -o '/assets/[^"]*\.js' body | head -n1)
check asset-br 200 -H 'accept-encoding: br' "$base$asset"
grep -qi 'content-encoding: br' headers; grep -qi 'immutable' headers
etag=$(grep -i '^etag:' headers | cut -d' ' -f2- | tr -d '\r')
check asset-304 304 -H 'accept-encoding: br' -H "if-none-match: $etag" "$base$asset"
check missing-asset 404 "$base/assets/does-not-exist.js"
check headers-file 404 "$base/_headers"
check license 200 "$base/LICENSE"
check unknown-api 404 "$base/api/not-ported-yet"
check traversal 404 "$base/..%2F..%2Fetc%2Fpasswd"
echo "migrations recorded: $(sqlite3 data/floway.db 'select count(*) from _migrations' 2>/dev/null || echo 'n/a (no sqlite3 cli)')"
echo "RSS after requests: $(awk '/VmRSS/{print $2, $3}' /proc/$pid/status)"
kill -TERM "$pid"; set +e; wait "$pid"; code=$?; set -e
echo "exit code on SIGTERM: $code"
[ "$code" = 143 ] || { echo "FAIL want 143"; exit 1; }
echo SMOKE_OK
