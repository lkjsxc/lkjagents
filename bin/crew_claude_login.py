"""Keep Claude OAuth renewal on the host and give native workers access only."""

import json
import os
from pathlib import Path
import stat
import subprocess
import sys
from tempfile import TemporaryDirectory
import time


RENEW_WINDOW_MS = 300_000  # Claude Code 2.1.330's earliest auth status renewal.
INPUT_MARGIN_MS = 60_000
PLANS = ("max", "pro", "team", "enterprise")
ACCESS_FIELDS = ("accessToken", "expiresAt", "scopes", "subscriptionType",
                 "subscriptionTypeSource", "subscriptionTypeVerifiedAt", "rateLimitTier")
LOGIN_LIMIT = 128 * 1024


class LoginUnavailable(RuntimeError):
    pass


def login_path():
    return Path.home() / ".claude/.credentials.json"


def file_identity(info):
    seconds, nanoseconds = divmod(info.st_mtime_ns, 1_000_000_000)
    return [info.st_dev, info.st_ino, seconds, nanoseconds]


def read_login(path):
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(fd, "rb") as stream:
            info = os.fstat(stream.fileno())
            if not stat.S_ISREG(info.st_mode):
                raise LoginUnavailable("claude_login_file")
            raw = stream.read(LOGIN_LIMIT + 1)
            if len(raw) > LOGIN_LIMIT or file_identity(info) != file_identity(os.fstat(stream.fileno())):
                raise LoginUnavailable("claude_login_file")
        row = json.loads(raw)
    except (OSError, ValueError, RecursionError):
        raise LoginUnavailable("claude_login_file") from None
    if not isinstance(row, dict) or not isinstance(row.get("claudeAiOauth"), dict):
        raise LoginUnavailable("claude_login_record")
    return row, file_identity(info)


def access_only(oauth):
    # Keep only the fields that the pinned CLI needs for bearer and plan routing.
    # Reject nested values, including in metadata fields, before projecting.
    value = {key: oauth[key] for key in ACCESS_FIELDS if key in oauth}
    if (not isinstance(value.get("accessToken"), str) or not value["accessToken"]
            or type(value.get("expiresAt")) is not int or value["expiresAt"] <= 0
            or not isinstance(value.get("scopes"), list)
            or "user:inference" not in value["scopes"]
            or any(not isinstance(scope, str) for scope in value["scopes"])
            or value.get("subscriptionType") not in PLANS
            or any(value.get(key) is not None and not isinstance(value[key], str)
                   for key in ("subscriptionTypeSource", "rateLimitTier"))
            or (value.get("subscriptionTypeVerifiedAt") is not None
                and type(value["subscriptionTypeVerifiedAt"]) is not int)):
        raise LoginUnavailable("claude_login_access")
    return value


def mount_projection(source, target, uid, gid):
    row, identity = read_login(source)
    projection = {"claudeAiOauth": access_only(row["claudeAiOauth"]), "crewSourceIdentity": identity}
    # The unit has already mounted its own /tmp tmpfs. Remove the source name
    # after binding so only the read-only mount retains the anonymous file.
    with TemporaryDirectory(prefix="crew-claude-login-", dir="/tmp") as directory:
        path = Path(directory) / "access.json"
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "w") as stream:
            os.fchown(stream.fileno(), uid, gid)
            json.dump(projection, stream)
        subprocess.run(["/usr/bin/mount", "--bind", path, target], check=True)
        subprocess.run(["/usr/bin/mount", "-o", "remount,bind,ro", target], check=True)


def projected_login():
    row, _ = read_login(login_path())
    identity = row.get("crewSourceIdentity")
    oauth = row["claudeAiOauth"]
    if (set(row) != {"claudeAiOauth", "crewSourceIdentity"}
            or not isinstance(identity, list) or len(identity) != 4
            or any(type(part) is not int for part in identity)
            or oauth != access_only(oauth)):
        raise LoginUnavailable("claude_login_projection")
    return identity, oauth["expiresAt"]


def renew_host(state, runtime):
    """Run under the maintenance lock, using the CLI's shared host credential lock."""
    from crew_seat import read_json, write_json

    path = login_path()
    try:
        row, identity = read_login(path)
    except LoginUnavailable:
        return
    oauth = row["claudeAiOauth"]
    expires = oauth.get("expiresAt")
    if (not oauth.get("refreshToken") or type(expires) is not int
            or expires - time.time_ns() // 1_000_000 > RENEW_WINDOW_MS):
        return
    fence = state / "maintenance" / "claude-login-attempt.json"
    if read_json(fence) == identity:
        return
    # A timeout may follow a consumed refresh token. Persist the attempt before
    # entering the CLI so maintenance never retries that same login snapshot.
    write_json(fence, identity)
    env = {key: os.environ[key] for key in ("HOME", "USER", "LOGNAME", "TZ") if key in os.environ}
    env.update(PATH="/usr/local/bin:/usr/bin:/bin", LC_ALL="C.UTF-8", DISABLE_AUTOUPDATER="1",
               DISABLE_NONESSENTIAL_TRAFFIC="1")
    subprocess.run([runtime, "auth", "status"], cwd=fence.parent, env=env, timeout=75,
                   stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    updated, observed = read_login(path)
    new_expiry = access_only(updated["claudeAiOauth"])["expiresAt"]
    if identity == observed or new_expiry <= time.time_ns() // 1_000_000 + RENEW_WINDOW_MS:
        raise LoginUnavailable("claude_login_renewal_unconfirmed")


if __name__ == "__main__":
    try:
        source, target, uid, gid = sys.argv[1:]
        mount_projection(Path(source), Path(target), int(uid), int(gid))
    except (LoginUnavailable, OSError, ValueError, subprocess.SubprocessError):
        raise SystemExit("Claude access projection unavailable") from None
