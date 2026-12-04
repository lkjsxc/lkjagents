#!/usr/bin/env bash
set -euo pipefail
root=$(cd -- "$(dirname -- "$0")/.." && pwd)
binary=$(realpath "${1:-$root/target/debug/crew}")
sandbox=$(mktemp -d)
trap 'if [[ -n ${pid:-} ]]; then kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; fi; rm -rf -- "$sandbox"' EXIT
umask 077
mkdir "$sandbox/home" "$sandbox/state"
export HOME="$sandbox/home" CREW_STATE="$sandbox/state"
unset CREW_NAME CREW_PARENT CREW_BROWSER_DIR CREW_BROWSER_INSTANCE
"$binary" --help > "$sandbox/help"
"$binary" core --config "$root/examples/core.json" > "$sandbox/core.log" 2>&1 &
pid=$!
for _ in {1..100}; do
    [[ -S "$CREW_STATE/core.sock" ]] && break
    kill -0 "$pid" || { cat "$sandbox/core.log" >&2; exit 1; }
    sleep .1
done
[[ -S "$CREW_STATE/core.sock" ]]
"$binary" status > "$sandbox/status.json"
"$binary" send lead --from owner --id public-smoke 'public smoke message' > "$sandbox/send.json"
for _ in {1..50}; do
    if "$binary" inbox lead > "$sandbox/inbox" && grep -q 'public smoke message' "$sandbox/inbox"; then break; fi
    sleep .1
done
grep -q 'public smoke message' "$sandbox/inbox"
"$binary" inbox lead > "$sandbox/second"
! grep -q 'public smoke message' "$sandbox/second"
printf '%s\n' 'lkjagents smoke: core, status, addressed mail and inbox acknowledgement passed'
