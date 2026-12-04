"""Read the browser adapter's submission ledger under its append lock."""
import fcntl
import json
import os

LOG = os.environ.get("CREW_CHATGPT_SUBMITTED", os.path.join(os.environ.get("CREW_STATE", os.path.expanduser("~/.local/state/crew")), "submitted.jsonl"))


def read_records(log):
    for line in log:
        try:
            row = json.loads(line)
        except ValueError:
            continue
        if isinstance(row, dict):
            yield row


def recorded(path=LOG):
    try:
        log = open(path, encoding="utf-8")
    except FileNotFoundError:
        return []
    with log:
        fcntl.flock(log, fcntl.LOCK_SH)
        return list(read_records(log))
