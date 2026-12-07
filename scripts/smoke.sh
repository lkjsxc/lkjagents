#!/usr/bin/env bash
set -euo pipefail
root=$(cd -- "$(dirname -- "$0")/.." && pwd)
binary=$(realpath -- "${1:-$root/target/debug/crew}")
[[ -x "$binary" ]] || { echo "Build the crew binary first: $binary" >&2; exit 1; }
umask 077
sandbox=$(mktemp -d)
pid=
stop_core() {
    if [[ -n "$pid" ]]; then
        kill "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
        pid=
    fi
}
cleanup() {
    stop_core
    rm -rf -- "$sandbox"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
mkdir "$sandbox/home" "$sandbox/state"
crew=(env -i PATH=/usr/bin:/bin HOME="$sandbox/home" CREW_STATE="$sandbox/state" "$binary")

start_core() {
    "${crew[@]}" core --config "$root/examples/core.json" > "$sandbox/core.log" 2>&1 &
    pid=$!
    for _ in {1..100}; do
        if "${crew[@]}" status > /dev/null 2>&1; then return; fi
        kill -0 "$pid" 2>/dev/null || break
        sleep .1
    done
    echo "Core did not answer crew status" >&2
    cat "$sandbox/core.log" >&2
    return 1
}

message='Please review the parser change.'
send=(send lead --from owner --id parser-review "$message")
start_core
"${crew[@]}" "${send[@]}" > "$sandbox/send"
stop_core
start_core
"${crew[@]}" "${send[@]}" > "$sandbox/retry"
python3 - "$sandbox/send" "$sandbox/retry" <<'PY'
import json
import sys
from pathlib import Path

first, retry = (json.loads(Path(path).read_text()) for path in sys.argv[1:])
if (first.get("outcome"), retry.get("outcome")) != ("admitted", "noop"):
    sys.exit("Expected one admission and one duplicate acknowledgement")
if first["mail_id"] != retry["mail_id"] or first["body_hash"] != retry["body_hash"]:
    sys.exit("The retry acknowledged a different message")
PY
"${crew[@]}" inbox lead > "$sandbox/first"
[[ $(grep -Fxc -- "$message" "$sandbox/first") == 1 ]]
"${crew[@]}" inbox lead > "$sandbox/second"
grep -Fxq '(no unread mail for lead)' "$sandbox/second"
if grep -Fxq -- "$message" "$sandbox/second"; then
    echo "A second inbox read repeated the message" >&2
    exit 1
fi
"${crew[@]}" inbox lead --all > "$sandbox/history"
[[ $(grep -Fxc -- "$message" "$sandbox/history") == 1 ]]
echo 'PASS: mail survived a Core restart, retry added no duplicate, and the read is in history.'
