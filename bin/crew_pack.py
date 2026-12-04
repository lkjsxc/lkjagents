#!/usr/bin/env python3
"""Build a bounded local context pack from an explicit repository allowlist."""
import argparse
from contextlib import contextmanager, ExitStack
from datetime import datetime, time, timedelta
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
from zoneinfo import ZoneInfo

from crew_private import DEFAULT_STATE, artifact_dir, read_bytes, write_artifact


PACKAGE_ROOT = Path(__file__).resolve().parents[1]
SETTINGS = PACKAGE_ROOT / "package.json"
ROOT = Path(json.loads(SETTINGS.read_text())["checkout"]) if SETTINGS.is_file() else PACKAGE_ROOT
MAX_SOURCE_BYTES = 256 * 1024
MAX_PACK_BYTES = 12 * 1024
FORMAT = 1
JST = ZoneInfo("Asia/Tokyo")
REFRESH_AT = time(3)
ACTIVE_PROFILES = ("crew",)
PROFILES = {"crew": (ROOT, (
    ("charters/common.md", "Working with a team", 20),
    ("charters/common.md", "Reporting", 20),
    ("evals/model-fitness.md", "Rules for fairness", 20),
))}
HEADING = re.compile(r"^ {0,3}#{1,6} +(.+?) *#* *$")
FENCE = re.compile(r"^ {0,3}(`{3,}|~{3,})(.*)$")
SHA256 = re.compile(r"[0-9a-f]{64}")


def session_checkout(cwd):
    # Inherited Git overrides could resolve a different checkout from the requested cwd.
    env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
    try:
        result = subprocess.run(
            ["git", "-C", cwd, "rev-parse", "--path-format=absolute", "--show-toplevel", "--git-common-dir"],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=env, timeout=2, check=True,
        )
        root, common = os.fsdecode(result.stdout).splitlines()
        if not Path(cwd).resolve().is_relative_to(root):
            return None
        identity = Path(common).resolve()
        for profile, (repo, _) in PROFILES.items():
            # The crew profile must also work when running the command from a linked worktree.
            canonical = ROOT.parent / "crew" if profile == "crew" and not (repo / ".git").is_dir() else repo
            if identity == (canonical / ".git").resolve():
                return profile, Path(root)
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError):
        pass
    return None


@contextmanager
def open_source(root, relative):
    dirs = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
    with ExitStack() as stack:
        parent = os.open(root, dirs)
        stack.callback(os.close, parent)
        parts = Path(relative).parts
        for part in parts[:-1]:
            parent = os.open(part, dirs, dir_fd=parent)
            stack.callback(os.close, parent)
        flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
        fd = os.open(parts[-1], flags, dir_fd=parent)
        with os.fdopen(fd, "rb") as source:
            info = os.fstat(source.fileno())
            if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
                raise ValueError(f"{relative} must be a regular file with one link")
            if info.st_size > MAX_SOURCE_BYTES:
                raise ValueError(f"{relative} exceeds the {MAX_SOURCE_BYTES // 1024} KiB source limit")
            yield source


def fingerprint(source):
    info = os.fstat(source.fileno())
    return [info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns]


def read_source(source, relative, expected):
    data = source.read(MAX_SOURCE_BYTES + 1)
    if len(data) > MAX_SOURCE_BYTES or b"\x00" in data:
        raise ValueError(f"{relative} must be UTF-8 text within {MAX_SOURCE_BYTES // 1024} KiB")
    if fingerprint(source) != expected:
        raise ValueError(f"{relative} changed while reading the context pack sources")
    return data


def sections(lines):
    """Find heading lines while ignoring examples inside Markdown fences."""
    active = None
    for index, line in enumerate(lines):
        fence = FENCE.match(line)
        if active:
            if fence and fence[1].startswith(active) and not fence[2].strip():
                active = None
        elif fence:
            active = fence[1]
        elif match := HEADING.match(line):
            yield index, match[1]


def excerpt(text, path, heading, limit):
    lines = text.splitlines()
    headings = [*sections(lines), (len(lines), "")]
    accepted = (heading,) if isinstance(heading, str) else heading
    for (start, title), (end, _) in zip(headings, headings[1:]):
        if title in accepted:
            count = min(start + limit, end)
            content = "\n".join(lines[start:count]).rstrip()
            longest = max((len(s) for s in re.findall(r"~{3,}", content)), default=2)
            fence = "~" * (longest + 1)
            line_count = len(content.splitlines())
            label = f"{path}:{start + 1}-{start + line_count}"
            tail = "\n\nFurther lines in this section omitted." if count < end else ""
            return f"## {title}\n\n`{label}`\n\n{fence}text\n{content}\n{fence}{tail}\n"
    raise ValueError(f"{path} has no {heading!r} heading")


def digest(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True).encode()).hexdigest()


def pack_size(path):
    try:
        info = path.lstat()
    except FileNotFoundError:
        return None
    if (not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid()
            or info.st_mode & 0o077 or not 0 < info.st_size <= MAX_PACK_BYTES):
        raise ValueError(f"invalid private pack at {path}")
    return info.st_size


def read_record(path):
    try:
        record = json.loads(read_bytes(path, 8 * 1024))
    except (OSError, ValueError, RecursionError):
        return {}
    return record if isinstance(record, dict) else {}


def write_record(path, record):
    write_artifact(path, (json.dumps(record, indent=2) + "\n").encode())


def git_source(root, *args):
    env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
    try:
        return subprocess.run(
            ["git", "-C", str(root), *args], env=env, capture_output=True, check=True, timeout=5,
        ).stdout
    except (OSError, subprocess.SubprocessError) as exc:
        raise ValueError(f"cannot read Git source {args[-1]} in {root}") from exc


def build_example_app_main(root, selection, state):
    commit = git_source(root, "rev-parse", "--verify", "refs/remotes/origin/main^{commit}").decode().strip()
    sources = {}
    for path in dict.fromkeys(entry[0] for entry in selection):
        blob = f"{commit}:{path}"
        if int(git_source(root, "cat-file", "-s", blob)) > MAX_SOURCE_BYTES:
            raise ValueError(f"{path} exceeds the {MAX_SOURCE_BYTES // 1024} KiB source limit")
        sources[path] = git_source(root, "cat-file", "blob", blob)
    hashes = {path: hashlib.sha256(data).hexdigest() for path, data in sources.items()}
    label = f"Fetched `origin/main` commit `{commit}`. Use it as the worktree base."
    directory = artifact_dir(state, "packs")
    dest = directory / f"{digest((FORMAT, 'example_app', selection, hashes, label))}.md"
    size, reused = save_pack(dest, "example_app", selection, sources, hashes, label)
    return dest, reused, sum(map(len, sources.values())), size


def build(profile, state, repo=None):
    default, selection = PROFILES[profile]
    root = Path(default if repo is None else repo).absolute()
    label = None
    if profile == "example_app":
        if root.resolve() == default.resolve():
            return build_example_app_main(root, selection, state)
        commit = git_source(root, "rev-parse", "--verify", "HEAD^{commit}").decode().strip()
        label = f"Checkout at commit `{commit}`. Excerpts include local edits."
    with ExitStack() as stack:
        files = {path: stack.enter_context(open_source(root, path)) for path in dict.fromkeys(s[0] for s in selection)}
        stamps = {path: fingerprint(stream) for path, stream in files.items()}
        input_bytes = sum(stamp[2] for stamp in stamps.values())
        directory = artifact_dir(state, "packs")
        index = directory / f"checkout-{digest((FORMAT, profile, selection, str(root)))}.json"
        cached = read_record(index)
        hashes = cached.get("hashes")
        if (cached.get("sources") == stamps and isinstance(hashes, dict) and hashes.keys() == stamps.keys()
                and all(isinstance(value, str) and SHA256.fullmatch(value) for value in hashes.values())):
            key = digest((FORMAT, profile, selection, hashes, label) if label else (FORMAT, profile, selection, hashes))
            dest = directory / f"{key}.md"
            if size := pack_size(dest):
                return dest, True, input_bytes, size
        sources = {path: read_source(stream, path, stamps[path]) for path, stream in files.items()}

    hashes = {path: hashlib.sha256(data).hexdigest() for path, data in sources.items()}
    key = digest((FORMAT, profile, selection, hashes, label) if label else (FORMAT, profile, selection, hashes))
    dest = directory / f"{key}.md"
    size, reused = save_pack(dest, profile, selection, sources, hashes, label)
    write_record(index, {"hashes": hashes, "sources": stamps})
    return dest, reused, input_bytes, size


def save_pack(dest, profile, selection, sources, hashes, label):
    size = pack_size(dest)
    reused = size is not None
    if not reused:
        pack = render_pack(profile, selection, sources, hashes, label)
        reused = not write_artifact(dest, pack, reuse=True)
        size = pack_size(dest) if reused else len(pack)
        if size is None:
            raise ValueError(f"private pack disappeared at {dest}")
    return size, reused


def render_pack(profile, selection, sources, hashes, label):
    source_lines = [f"- `{path}` · SHA-256 `{digest}`" for path, digest in hashes.items()]
    texts = {path: data.decode("utf-8") for path, data in sources.items()}
    excerpts = [excerpt(texts[path], path, heading, limit) for path, heading, limit in selection]
    pack = "\n".join([f"# {profile} context pack", "", label or "Local source excerpts.", "",
                      *source_lines, "", *excerpts]).encode("utf-8")
    if len(pack) > MAX_PACK_BYTES:
        raise ValueError(f"{profile} excerpts exceed the {MAX_PACK_BYTES // 1024} KiB pack limit")
    return pack


def refresh_nightly(state, *, instant=None):
    """Refresh the most recent due day while crew keep holds its existing lock."""
    local = datetime.now(JST) if instant is None else instant.astimezone(JST)
    day = local.date() - timedelta(days=local.time() < REFRESH_AT)
    status = artifact_dir(state, "packs") / "nightly.json"
    previous = read_record(status).get("day")
    if isinstance(previous, str) and previous >= day.isoformat():
        return

    results = {}
    for profile in ACTIVE_PROFILES:
        try:
            path, reused, _, _ = build(profile, state)
            results[profile] = {"pack": path.name, "reused": reused}
        except (OSError, ValueError) as exc:
            results[profile] = {"error": str(exc)}
    write_record(status, {"day": day.isoformat(), "profiles": results})
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("profile", choices=PROFILES)
    parser.add_argument("--repo", type=Path, help="checkout to use for this profile's allowlisted files")
    parser.add_argument("--state", type=Path, default=Path(os.environ.get("CREW_STATE", DEFAULT_STATE)))
    parser.add_argument("--path", action="store_true", help="print only the private pack path")
    args = parser.parse_args()
    try:
        dest, reused, source_bytes, pack_bytes = build(args.profile, args.state, args.repo)
    except (OSError, ValueError) as exc:
        parser.exit(1, f"{exc}\n")
    if args.path:
        print(dest)
    else:
        print(f"{'Reused' if reused else 'Built'} {dest} ({pack_bytes:,} bytes from {source_bytes:,} source bytes)")


if __name__ == "__main__":
    main()
