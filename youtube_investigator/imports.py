import os
import stat
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path
from typing import BinaryIO

MEDIA = {"wav", "mp3", "flac", "ogg", "aac", "mp4", "m4a", "mov", "webm", "mkv"}


@contextmanager
def open_import(root: Path | None, name: str, limit: int) -> Iterator[BinaryIO]:
    if root is None:
        raise ValueError("File imports disabled. Configure a dedicated IMPORT_ROOT")
    path = Path(name)
    if (
        not path.parts
        or path.anchor
        or ".." in path.parts
        or "\x00" in name
        or "\\" in name
        or ":" in name
    ):
        raise ValueError("Provide a relative path inside IMPORT_ROOT")
    try:
        # Open each component relative to a pinned directory, refusing symlinks and FIFOs.
        if os.open not in os.supports_dir_fd or not hasattr(os, "O_NOFOLLOW"):
            raise ValueError("File imports require POSIX directory descriptors")
        fd = os.open(root, os.O_RDONLY | os.O_DIRECTORY)
        try:
            for i, part in enumerate(path.parts):
                flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
                if i < len(path.parts) - 1:
                    flags |= os.O_DIRECTORY
                child = os.open(part, flags, dir_fd=fd)
                os.close(fd)
                fd = child
            info = os.fstat(fd)
            if not stat.S_ISREG(info.st_mode) or info.st_size > limit:
                raise ValueError("Expected a regular file within configured size limits")
            stream = os.fdopen(fd, "rb")
            fd = -1
        finally:
            if fd >= 0:
                os.close(fd)
    except OSError:
        raise ValueError(
            "Cannot open import. Check relative path, permissions and symlinks"
        ) from None
    with stream:
        yield stream


def read_import(root: Path | None, name: str, limit: int) -> bytes:
    with open_import(root, name, limit) as stream:
        data = stream.read(limit + 1)
    if len(data) > limit:
        raise ValueError("Import exceeds configured size limit")
    return data
