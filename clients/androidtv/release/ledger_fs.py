"""Descriptor-relative, no-follow file access for the release ledger and publish evidence (issue #685).

Every directory is reached by a component walk from `/` with `O_NOFOLLOW`, then used only through its
descriptor. Names are resolved with `dir_fd`, files are proven regular with `fstat`, and every unexpected
result raises `Refused`.
"""

from __future__ import annotations

import contextlib
import ctypes
import errno
import os
import secrets
import stat

_NOFOLLOW = os.O_NOFOLLOW | os.O_CLOEXEC
_DIR = os.O_RDONLY | os.O_DIRECTORY | _NOFOLLOW
_WALK = _DIR | getattr(os, "O_PATH", 0)  # traversal needs search permission only
_RENAME_EXCHANGE = 2
MAX_ROW = 1 << 20


class Refused(Exception):
    """Fail closed: the publisher will not write."""


def absolute(path: str | os.PathLike[str]) -> str:
    """Absolute form of `path` without resolving any link; `..` is refused because it cannot be normalised safely."""
    text = os.fspath(path)
    if ".." in text.split("/"):
        raise Refused(f"path must not contain '..': {text}")
    return os.path.abspath(text)


def identity(fd: int) -> tuple[int, int]:
    st = os.fstat(fd)
    return st.st_dev, st.st_ino


def entry_identity(dirfd: int, name: str) -> tuple[int, int] | None:
    try:
        st = os.stat(name, dir_fd=dirfd, follow_symlinks=False)
    except FileNotFoundError:
        return None
    return st.st_dev, st.st_ino


def open_child_dir(dirfd: int, name: str, *, create: bool = False, flags: int = _DIR) -> int:
    """Open a sub-directory of `dirfd` without following a link. `FileNotFoundError` when it does not exist."""
    if create:
        try:
            os.mkdir(name, 0o755, dir_fd=dirfd)
        except FileExistsError:
            pass
        else:
            sync_dir(dirfd)
    try:
        return os.open(name, flags, dir_fd=dirfd)
    except FileNotFoundError:
        raise
    except OSError as exc:
        raise Refused(f"refusing {name!r}: not a real directory ({exc.strerror})") from exc


def open_dir(path: str, *, create: bool = False) -> int:
    """Walk an absolute path from `/`, refusing a symlink at every component."""
    parts = [p for p in path.split("/") if p]
    fd = os.open("/", _DIR)
    try:
        for index, part in enumerate(parts):
            nxt = open_child_dir(fd, part, create=create, flags=_DIR if index == len(parts) - 1 else _WALK)
            os.close(fd)
            fd = nxt
    except BaseException:
        os.close(fd)
        raise
    return fd


def sync_dir(dirfd: int) -> None:
    fd = os.open(".", _DIR, dir_fd=dirfd)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def require_same(path: str, fd: int) -> None:
    """The path still names the directory held by `fd`."""
    try:
        now = open_dir(path)
    except FileNotFoundError:
        raise Refused(f"{path} disappeared while in use") from None
    try:
        if identity(now) != identity(fd):
            raise Refused(f"{path} was replaced while in use")
    finally:
        os.close(now)


def _open_regular(dirfd: int, name: str) -> int | None:
    # O_NONBLOCK: a FIFO planted at a row name must be refused, not block the publisher.
    try:
        fd = os.open(name, os.O_RDONLY | os.O_NONBLOCK | _NOFOLLOW, dir_fd=dirfd)
    except FileNotFoundError:
        return None
    except OSError as exc:
        raise Refused(f"refusing {name!r}: {exc.strerror}") from exc
    if not stat.S_ISREG(os.fstat(fd).st_mode):
        os.close(fd)
        raise Refused(f"refusing {name!r}: not a regular file")
    return fd


def _read_fd(fd: int, name: str) -> bytes:
    os.lseek(fd, 0, os.SEEK_SET)
    data = bytearray()
    while chunk := os.read(fd, 1 << 16):
        data += chunk
        if len(data) > MAX_ROW:
            raise Refused(f"refusing {name!r}: larger than {MAX_ROW} bytes")
    return bytes(data)


def read_file(dirfd: int, name: str) -> bytes | None:
    fd = _open_regular(dirfd, name)
    if fd is None:
        return None
    try:
        return _read_fd(fd, name)
    finally:
        os.close(fd)


def _write_all(fd: int, data: bytes) -> None:
    view = memoryview(data)
    while view:
        view = view[os.write(fd, view) :]
    os.fsync(fd)


def _rename_exchange(dirfd: int, a: str, b: str) -> None:
    """Atomically swap two names. POSIX has no compare-and-swap rename; this lets us check what we displaced."""
    fn = getattr(ctypes.CDLL(None, use_errno=True), "renameat2", None)
    if fn is None:
        raise Refused("replacing a ledger row needs Linux renameat2(RENAME_EXCHANGE)")
    if fn(dirfd, os.fsencode(a), dirfd, os.fsencode(b), _RENAME_EXCHANGE) != 0:
        code = ctypes.get_errno()
        raise Refused(f"cannot exchange {a!r} and {b!r}: {os.strerror(code or errno.EIO)}")


def install(dirfd: int, name: str, data: bytes, expected: bytes | None) -> None:
    """Make `name` hold `data`, only if it holds `expected` (None: does not exist) up to the atomic step.

    A new file is linked in exclusively. A replacement is exchanged in; if the displaced file is not the one that
    was verified, it is exchanged back. A raise does not promise what `name` holds: the caller must hold
    `unverified` around this call. Unlinks are identity-checked first, but POSIX cannot bind the check to the unlink.
    """
    old_fd = _open_regular(dirfd, name)
    try:
        if (old_fd is None) != (expected is None) or (old_fd is not None and _read_fd(old_fd, name) != expected):
            raise Refused(f"{name!r} changed since it was read")
        tmp = f".{name}.{secrets.token_hex(16)}.tmp"
        fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL | _NOFOLLOW, 0o600, dir_fd=dirfd)
        removable = {identity(fd)}
        try:
            try:
                _write_all(fd, data)
            finally:
                os.close(fd)
            if old_fd is None:
                try:
                    os.link(tmp, name, src_dir_fd=dirfd, dst_dir_fd=dirfd, follow_symlinks=False)
                except FileExistsError:
                    raise Refused(f"{name!r} appeared while it was being created") from None
            else:
                _rename_exchange(dirfd, tmp, name)
                if entry_identity(dirfd, tmp) != identity(old_fd) or _read_fd(old_fd, name) != expected:
                    _rename_exchange(dirfd, tmp, name)
                    raise Refused(f"{name!r} was swapped while it was being replaced")
                removable.add(identity(old_fd))
        finally:
            if entry_identity(dirfd, tmp) in removable:
                os.unlink(tmp, dir_fd=dirfd)
        sync_dir(dirfd)
        if read_file(dirfd, name) != data:
            raise Refused(f"{name!r} does not hold the bytes just written")
    finally:
        if old_fd is not None:
            os.close(old_fd)


@contextlib.contextmanager
def unverified(dirfd: int, marker: str):
    """Hold a durable `marker` while a write is not proven. Only a normal exit removes it.

    Any exception, an interrupt or a killed process leaves it behind, and readers refuse what it covers. Another
    process's file cannot be removed atomically after a lost race, so the row is distrusted instead.
    """
    try:
        fd = os.open(marker, os.O_WRONLY | os.O_CREAT | os.O_EXCL | _NOFOLLOW, 0o600, dir_fd=dirfd)
    except FileExistsError:
        raise Refused(f"{marker!r}: an earlier write was not verified; reconcile with the remote ledger") from None
    try:
        sync_dir(dirfd)
        yield
        if entry_identity(dirfd, marker) != identity(fd):
            raise Refused(f"{marker!r} was replaced during the write")
        os.unlink(marker, dir_fd=dirfd)
        sync_dir(dirfd)
    finally:
        os.close(fd)


class Evidence:
    """An evidence file reserved exclusively before publication, outside the ledger checkout.

    The parent and file descriptors are held until `close`. Without a successful `write`, the reserved file is
    emptied through its descriptor (wherever it was moved to), and `close` removes the name in the held directory
    if it is still the reserved file.
    """

    def __init__(self, path: str | os.PathLike[str], forbidden: str):
        self.path = absolute(path)
        self.parent, self.name = os.path.split(self.path)
        self.written = False
        self._dirfd = self._fd = -1
        try:
            forbidden_fd = open_dir(absolute(forbidden))
            try:
                self._forbidden = identity(forbidden_fd)
            finally:
                os.close(forbidden_fd)
            self._dirfd = open_dir(self.parent)
            self._require_outside()
            self._fd = os.open(self.name, os.O_WRONLY | os.O_CREAT | os.O_EXCL | _NOFOLLOW, 0o600, dir_fd=self._dirfd)
            self._verify()  # the parent may have moved between the check and the create
        except OSError as exc:
            self.close()
            raise Refused(f"cannot reserve evidence file {self.path}: {exc.strerror}") from exc
        except BaseException:
            self.close()
            raise

    def _require_outside(self) -> None:
        """Climb `..` from the held directory: no ancestor, itself included, is the ledger checkout."""
        fd = os.dup(self._dirfd)
        try:
            while True:
                here = identity(fd)
                if here == self._forbidden:
                    raise Refused(f"evidence path {self.path} is inside the ledger checkout")
                up = os.open("..", _WALK, dir_fd=fd)
                os.close(fd)
                fd = up
                if identity(fd) == here:
                    return
        finally:
            os.close(fd)

    def _verify(self) -> None:
        require_same(self.parent, self._dirfd)
        self._require_outside()
        if entry_identity(self._dirfd, self.name) != identity(self._fd):
            raise Refused(f"evidence file {self.path} was replaced")
        if os.fstat(self._fd).st_nlink != 1:
            raise Refused(f"evidence file {self.path} has another hard link")

    def write(self, data: bytes) -> None:
        try:
            self._verify()
            _write_all(self._fd, data)
            sync_dir(self._dirfd)
            self._verify()
        except OSError as exc:
            self._empty()
            raise Refused(f"cannot write evidence file {self.path}: {exc.strerror}") from exc
        except BaseException:
            self._empty()
            raise
        self.written = True

    def _empty(self) -> None:
        with contextlib.suppress(OSError):
            os.ftruncate(self._fd, 0)
            os.fsync(self._fd)

    def close(self) -> None:
        try:
            if self._fd >= 0:
                if not self.written and entry_identity(self._dirfd, self.name) == identity(self._fd):
                    os.unlink(self.name, dir_fd=self._dirfd)
                os.close(self._fd)
        finally:
            self._fd = -1
            if self._dirfd >= 0:
                os.close(self._dirfd)
                self._dirfd = -1
