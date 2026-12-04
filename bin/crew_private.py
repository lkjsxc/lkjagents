"""Owner-only directories and atomic local artifact writes."""
import os
from pathlib import Path
import stat
import tempfile


DEFAULT_STATE = Path.home() / ".local/state/crew"


def artifact_dir(state, name):
    directory = state / name
    directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    info = directory.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
        raise ValueError(f"expected an owner-only directory at {directory}")
    return directory


def read_bytes(path, limit):
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
    with os.fdopen(os.open(path, flags), "rb") as stream:
        if not stat.S_ISREG(os.fstat(stream.fileno()).st_mode):
            raise ValueError(f"expected a regular file at {path}")
        data = stream.read(limit + 1)
    if len(data) > limit:
        raise ValueError(f"input exceeds the {limit}-byte limit at {path}")
    return data


def sync_directory(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def write_artifact(path, data, *, reuse=False, durable=False):
    """Publish a complete file in the private directory, optionally preserving an existing file."""
    with tempfile.NamedTemporaryFile(dir=path.parent, prefix=".write-", delete=False) as out:
        temporary = Path(out.name)
        try:
            out.write(data)
            if durable:
                out.flush()
                os.fsync(out.fileno())
            out.close()
            if reuse:
                try:
                    os.link(temporary, path)
                except FileExistsError:
                    return False
            else:
                temporary.replace(path)
            if durable:
                sync_directory(path.parent)
            return True
        finally:
            temporary.unlink(missing_ok=True)
