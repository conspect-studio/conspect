#!/usr/bin/env python3
"""Android release identity and idempotent Google Play internal-track publisher (ADR-0115 slice 0).

Standard library only. Subcommands:

  version   --tag android/vX.Y.Z           print versionCode and versionName for a tag
  check-tag --tag T [--repo DIR]          tag is on main, unique, monotonic over all earlier android tags
  publish   --manifest M --aab A --ledger L [--dry-run]
                                           converge Play to the manifest, or no-op when it already matches
  seed-ledger ...                          write the verified bootstrap row (runbook step 5)
  inventory --package P                    read-only bundle/track inventory plus a disposable edit
                                           (insert, validate, delete) to prove service-account access

Exit codes: 0 converged or no-op; 3 pending (review or halted: read-only, nothing written);
1 refused (fail closed); 2 usage.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable, Protocol

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import ledger_fs  # noqa: E402
from ledger_fs import Refused  # noqa: E402

LEDGER_HELPER = HERE / "ledger-sync.sh"
BASE_FILE = HERE / "version-base.txt"
PLAY_CEILING = 2_100_000_000
TAG_RE = re.compile(r"^android/v(0|[1-9][0-9]*)\.(0|[1-9][0-9]{0,2})\.(0|[1-9][0-9]{0,2})$")
# Slices 0-4: the protected publisher only ever writes internal testing tracks (ADR-0115 runbook step 6).
ALLOWED_TRACKS = frozenset({"qa", "tv:qa"})
EXPECTED_PACKAGE = "studio.conspect.cast.tv"
PACKAGE_RE = re.compile(r"^[a-z][a-z0-9_]*(\.[a-z][a-z0-9_]*)+$")
EXIT_OK, EXIT_REFUSED, EXIT_USAGE, EXIT_PENDING = 0, 1, 2, 3
PENDING_STATES = frozenset(
    {
        "RELEASE_LIFECYCLE_STATE_NOT_SENT_FOR_REVIEW",
        "RELEASE_LIFECYCLE_STATE_IN_REVIEW",
        "RELEASE_LIFECYCLE_STATE_APPROVED_NOT_PUBLISHED",
        "RELEASE_LIFECYCLE_STATE_NOT_APPROVED",
    }
)


class Pending(Exception):
    """Remote is in review or halted; nothing was written."""


# ── release identity ─────────────────────────────────────────────────────────


def read_base(path: Path = BASE_FILE) -> int:
    lines = [ln.strip() for ln in path.read_text().splitlines() if ln.strip() and not ln.startswith("#")]
    if len(lines) != 1 or not lines[0].isdigit():
        raise Refused(f"{path} must hold exactly one integer line")
    return int(lines[0])


def version_for_tag(tag: str, base: int | None = None) -> tuple[int, str]:
    """versionCode = BASE + MAJOR*1_000_000 + MINOR*1_000 + PATCH; MINOR and PATCH 0-999."""
    m = TAG_RE.match(tag)
    if not m:
        raise Refused(f"not a release tag (android/vMAJOR.MINOR.PATCH, MINOR/PATCH 0-999): {tag!r}")
    major, minor, patch = (int(g) for g in m.groups())
    base = read_base() if base is None else base
    code = base + major * 1_000_000 + minor * 1_000 + patch
    if code > PLAY_CEILING:
        raise Refused(f"versionCode {code} exceeds Play's ceiling {PLAY_CEILING}")
    return code, f"{major}.{minor}.{patch}"


def _git(repo: Path, *args: str) -> str:
    return subprocess.run(["git", "-C", str(repo), *args], check=True, capture_output=True, text=True).stdout.strip()


def check_tag(tag: str, repo: Path, main_ref: str = "origin/main", base: int | None = None) -> dict[str, Any]:
    """The tag is an annotated/lightweight tag on main whose code exceeds every earlier android tag's code."""
    code, name = version_for_tag(tag, base)
    commit = _git(repo, "rev-list", "-n", "1", f"refs/tags/{tag}")
    try:
        _git(repo, "merge-base", "--is-ancestor", commit, main_ref)
    except subprocess.CalledProcessError as exc:
        raise Refused(f"{tag} -> {commit} is not on {main_ref}") from exc
    earlier = []
    for other in _git(repo, "tag", "-l", "android/v*").splitlines():
        if other == tag or not TAG_RE.match(other):
            continue
        other_code, _ = version_for_tag(other, base)
        other_commit = _git(repo, "rev-list", "-n", "1", f"refs/tags/{other}")
        if other_code == code:
            raise Refused(f"{other} already uses versionCode {code}")
        if other_code > code:
            # A higher tag must not be older than this one: no going back in history with a lower code.
            if _is_ancestor(repo, other_commit, commit):
                raise Refused(f"{tag} ({code}) is a descendant of higher-code {other} ({other_code})")
        earlier.append(other_code)
    return {"tag": tag, "commit": commit, "versionCode": code, "versionName": name}


def _is_ancestor(repo: Path, a: str, b: str) -> bool:
    return subprocess.run(["git", "-C", str(repo), "merge-base", "--is-ancestor", a, b]).returncode == 0


# ── manifest and ledger ─────────────────────────────────────────────────────


@dataclass(frozen=True)
class Manifest:
    package: str
    version_code: int
    tag: str
    tracks: tuple[str, ...]
    status: str
    release_notes: dict[str, str]
    release_name: str
    bootstrap_only: bool = False

    @staticmethod
    def load(path: Path, tag: str | None = None, package: str = EXPECTED_PACKAGE) -> "Manifest":
        raw = json.loads(path.read_text())
        if raw.get("package") != package:
            raise Refused(f"manifest package {raw.get('package')!r} is not the release target {package!r}")
        allowed = {"schema", "package", "tag", "tracks", "status", "releaseNotes", "formFactors", "releaseName", "bootstrapOnly"}
        unknown = set(raw) - allowed
        if raw.get("schema") != "conspect.android-release-manifest/v1" or unknown:
            raise Refused(f"manifest schema mismatch or unknown keys: {sorted(unknown)}")
        if tag is not None and raw["tag"] != tag:
            raise Refused(f"manifest tag {raw['tag']} != {tag}")
        code, name = version_for_tag(raw["tag"])
        tracks = tuple(raw["tracks"])
        if not tracks or len(set(tracks)) != len(tracks):
            raise Refused("manifest needs distinct tracks")
        bad = [t for t in tracks if t not in ALLOWED_TRACKS]
        if bad:
            raise Refused(f"tracks {bad} not in the internal-only allowlist {sorted(ALLOWED_TRACKS)}")
        expected_ff = sorted({"tv" if t.startswith("tv:") else "default" for t in tracks})
        if sorted(raw.get("formFactors", [])) != expected_ff:
            raise Refused(f"formFactors must be {expected_ff} for tracks {list(tracks)}")
        if raw.get("status") != "completed":
            raise Refused("internal releases use status 'completed' (Play offers no fraction on internal tracks)")
        notes = raw.get("releaseNotes", {})
        if not all(isinstance(v, str) and 0 < len(v) <= 500 for v in notes.values()):
            raise Refused("release notes must be 1-500 characters per language")
        if not isinstance(raw.get("bootstrapOnly", False), bool):
            raise Refused("bootstrapOnly must be a boolean")
        return Manifest(
            raw["package"], code, raw["tag"], tracks, raw["status"], notes, raw.get("releaseName", name), raw.get("bootstrapOnly", False)
        )


# (root, package, row file name) -> row bytes this process wrote and verified: the authority of a ledger that has
# no `committed`. It lives in memory, where another process that writes the directory cannot change it.
_WRITTEN: dict[tuple[str, str, str], bytes] = {}


class Ledger:
    """Durable release ledger: one JSON file per package/versionCode (the CI checks out a dedicated branch).

    Files are reached only through directory descriptors opened without following links (`ledger_fs`). `check`
    runs before every read and write (CLI: the checkout equals the remote branch). `sync` runs after every write
    and must make the row durable (CLI: commit and push). A failure of either aborts the run, so no remote commit
    happens before its intent is durable. A write never restores earlier bytes: `check` is the only authority.

    The directory is never the authority. POSIX cannot lock a name against another writer, so a row can be replaced
    after any check of a write. Trust is therefore decided on the bytes a read returns: they must be in the commit
    that `committed` names, or, without `committed`, be the bytes this process last wrote. A ledger without
    `committed` refuses every row that another process wrote, and does not detect a removed row.

    A write that did not verify leaves a marker in the root, and reads of what it covers are refused. In the CLI,
    `check` removes the marker and the unpushed row together.
    """

    def __init__(
        self,
        root: Path,
        sync: Callable[[dict[str, Any]], Any] | None = None,
        check: Callable[[], Any] | None = None,
        committed: Callable[[str], dict[str, str]] | None = None,
    ):
        self.root = Path(ledger_fs.absolute(root))
        self.sync = sync
        self.check = check
        self.committed = committed  # package -> {row file name: git blob id} in the commit `check` verified
        self._fd: int | None = None
        self._seen: dict[tuple[str, int], bytes | None] = {}  # row bytes as last read or written

    def __del__(self) -> None:
        if getattr(self, "_fd", None) is not None:
            os.close(self._fd)

    @staticmethod
    def encode(row: dict[str, Any]) -> bytes:
        return (json.dumps(row, indent=2, sort_keys=True) + "\n").encode()

    @staticmethod
    def _decode(data: bytes, name: str) -> dict[str, Any]:
        try:
            row = json.loads(data)
        except ValueError as exc:
            raise Refused(f"ledger row {name} is not JSON") from exc
        if not isinstance(row, dict):
            raise Refused(f"ledger row {name} is not a JSON object")
        return row

    def _path(self, package: str, code: int) -> Path:
        if not PACKAGE_RE.fullmatch(package) or type(code) is not int or code < 0:
            raise Refused(f"invalid ledger key {package!r}/{code!r}")
        return self.root / package / f"{code}.json"

    def _root_fd(self, create: bool = False) -> int | None:
        if self._fd is None:
            try:
                self._fd = ledger_fs.open_dir(str(self.root), create=create)
            except FileNotFoundError:
                return None
        else:
            ledger_fs.require_same(str(self.root), self._fd)
        return self._fd

    def _package_fd(self, package: str, create: bool = False) -> int | None:
        root = self._root_fd(create)
        if root is None:
            return None
        try:
            return ledger_fs.open_child_dir(root, package, create=create)
        except FileNotFoundError:
            return None

    def _require_committed(self, package: str, found: dict[str, bytes | None], complete: bool = False) -> None:
        """The bytes read (None: no row) are those of the authority: any other bytes are refused."""
        if self.committed is None:
            for name, data in found.items():
                if data is not None and data != _WRITTEN.get((str(self.root), package, name)):
                    raise Refused(f"ledger row {package}/{name} is not what this process wrote, and no commit proves it")
            return
        want = self.committed(package)
        if complete and set(want) - set(found):
            raise Refused(f"ledger rows of {package} differ from the verified commit: missing {sorted(set(want) - set(found))}")
        for name, data in found.items():
            oid = None
            if data is not None:
                algorithm = hashlib.sha256 if len(want.get(name, "")) == 64 else hashlib.sha1
                oid = algorithm(b"blob %d\0" % len(data) + data).hexdigest()
            if oid != want.get(name):
                raise Refused(f"ledger row {package}/{name} differs from the verified commit")

    def _require_current(self, package: str, fd: int) -> None:
        now = self._package_fd(package)
        try:
            if now is None or ledger_fs.identity(now) != ledger_fs.identity(fd):
                raise Refused(f"ledger directory {package} was replaced while in use")
        finally:
            if now is not None:
                os.close(now)

    @staticmethod
    def _marker(package: str, code: int) -> str:
        return f".{package}.{code}.untrusted"

    def _require_verified(self, package: str, code: int | None = None) -> None:
        """Call after reading: a marker outlives every failed write, so a later check cannot miss one."""
        root = self._root_fd()
        if root is None:
            return
        which = "[0-9]+" if code is None else str(code)
        pattern = re.compile(rf"\.{re.escape(package)}\.{which}\.untrusted")
        fd = os.open(".", os.O_RDONLY | os.O_DIRECTORY, dir_fd=root)
        try:
            found = sorted(n for n in os.listdir(fd) if pattern.fullmatch(n))
        finally:
            os.close(fd)
        if found:
            raise Refused(f"ledger write was not verified ({found[0]}); reconcile with the remote ledger")

    def get(self, package: str, code: int) -> dict[str, Any] | None:
        name = self._path(package, code).name
        if self.check is not None:
            self.check()
        data = None
        fd = self._package_fd(package)
        if fd is not None:
            try:
                data = ledger_fs.read_file(fd, name)
                self._require_current(package, fd)
            finally:
                os.close(fd)
        self._require_verified(package, code)
        self._require_committed(package, {name: data})
        self._seen[package, code] = data
        return None if data is None else self._decode(data, name)

    def rows(self, package: str) -> list[dict[str, Any]]:
        if not PACKAGE_RE.fullmatch(package):
            raise Refused(f"invalid package {package!r}")
        if self.check is not None:
            self.check()
        fd = self._package_fd(package)
        if fd is None:
            self._require_verified(package)
            self._require_committed(package, {}, complete=True)
            return []
        try:
            rows = []
            found: dict[str, bytes | None] = {}
            for name in sorted(n for n in os.listdir(fd) if n.endswith(".json")):
                data = ledger_fs.read_file(fd, name)
                if data is None:
                    raise Refused(f"ledger row {name} disappeared while in use")
                found[name] = data
                rows.append(self._decode(data, name))
            self._require_current(package, fd)
            self._require_verified(package)
            self._require_committed(package, found, complete=True)
            return rows
        finally:
            os.close(fd)

    def put(self, row: dict[str, Any]) -> None:
        package, code = row["package"], row["versionCode"]
        name = self._path(package, code).name
        data = self.encode(row)
        if self.check is not None:
            self.check()
        fd = self._package_fd(package, create=True)
        if fd is None:
            raise Refused(f"ledger directory for {package} cannot be created")
        try:
            with ledger_fs.unverified(self._root_fd(), self._marker(package, code)):
                # Compare with what this run last read, so a row that changed in between is never overwritten.
                if (package, code) in self._seen:
                    expected = self._seen[package, code]
                else:
                    expected = ledger_fs.read_file(fd, name)
                    self._require_committed(package, {name: expected})
                _WRITTEN.pop((str(self.root), package, name), None)  # nothing is trusted until the write is proven
                ledger_fs.install(fd, name, data, expected)
                self._require_current(package, fd)
            # A swap between the readback in `install` and the marker removal fails the write here. A later swap is
            # refused by the reader (and by `sync`, which pushes only these bytes).
            if ledger_fs.read_file(fd, name) != data:
                raise Refused(f"{name!r} was swapped before the write completed")
            _WRITTEN[str(self.root), package, name] = data
        finally:
            os.close(fd)
        self._seen[package, code] = data
        if self.sync is not None:
            self.sync(row)

    def bootstrap_row(self, package: str) -> dict[str, Any] | None:
        rows = [r for r in self.rows(package) if r.get("bootstrap") and r.get("verified")]
        return rows[0] if rows else None


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


# ── Play API ────────────────────────────────────────────────────────────────


class PlayApi(Protocol):
    def releases_list(self, track: str) -> list[dict[str, Any]]: ...
    def edit_insert(self) -> str: ...
    def edit_delete(self, edit: str) -> None: ...
    def bundles_list(self, edit: str) -> list[dict[str, Any]]: ...
    def bundles_upload(self, edit: str, data: bytes) -> dict[str, Any]: ...
    def tracks_list(self, edit: str) -> list[dict[str, Any]]: ...
    def track_update(self, edit: str, track: str, body: dict[str, Any]) -> dict[str, Any]: ...
    def edit_validate(self, edit: str) -> None: ...
    def edit_commit(self, edit: str) -> None: ...


class HttpPlayApi:
    ROOT = "https://androidpublisher.googleapis.com/androidpublisher/v3/applications"
    UPLOAD = "https://androidpublisher.googleapis.com/upload/androidpublisher/v3/applications"

    def __init__(self, package: str, token: str):
        self.package, self._token = package, token

    def _call(self, method: str, url: str, body: Any = None, data: bytes | None = None, ctype: str = "application/json", timeout: int = 120) -> Any:
        if body is not None:
            data = json.dumps(body).encode()
        req = urllib.request.Request(url, data=data, method=method)
        req.add_header("Authorization", f"Bearer {self._token}")
        if data is not None:
            req.add_header("Content-Type", ctype)
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                text = resp.read().decode()
        except urllib.error.HTTPError as exc:
            detail = exc.read().decode(errors="replace")[:2000]
            raise PlayHttpError(exc.code, f"{method} {url.split('?')[0]} -> {exc.code}: {detail}") from None
        return json.loads(text) if text.strip() else {}

    def _app(self) -> str:
        return f"{self.ROOT}/{urllib.parse.quote(self.package)}"

    def releases_list(self, track: str) -> list[dict[str, Any]]:
        url = f"{self._app()}/tracks/{urllib.parse.quote(track, safe='')}/releases"
        return self._call("GET", url).get("releases", [])

    def edit_insert(self) -> str:
        return self._call("POST", f"{self._app()}/edits", body={})["id"]

    def edit_delete(self, edit: str) -> None:
        self._call("DELETE", f"{self._app()}/edits/{edit}")

    def bundles_list(self, edit: str) -> list[dict[str, Any]]:
        return self._call("GET", f"{self._app()}/edits/{edit}/bundles").get("bundles", [])

    def bundles_upload(self, edit: str, data: bytes) -> dict[str, Any]:
        url = f"{self.UPLOAD}/{urllib.parse.quote(self.package)}/edits/{edit}/bundles?uploadType=media"
        return self._call("POST", url, data=data, ctype="application/octet-stream", timeout=900)

    def tracks_list(self, edit: str) -> list[dict[str, Any]]:
        return self._call("GET", f"{self._app()}/edits/{edit}/tracks").get("tracks", [])

    def track_update(self, edit: str, track: str, body: dict[str, Any]) -> dict[str, Any]:
        return self._call("PUT", f"{self._app()}/edits/{edit}/tracks/{urllib.parse.quote(track, safe='')}", body=body)

    def edit_validate(self, edit: str) -> None:
        self._call("POST", f"{self._app()}/edits/{edit}:validate")

    def edit_commit(self, edit: str) -> None:
        self._call("POST", f"{self._app()}/edits/{edit}:commit?changesInReviewBehavior=ERROR_IF_IN_REVIEW")


class PlayHttpError(Exception):
    def __init__(self, status: int, message: str):
        super().__init__(message)
        self.status = status


def access_token_from_env() -> str:
    """PLAY_ACCESS_TOKEN (workload identity federation) or a service-account JSON at PLAY_SERVICE_ACCOUNT_FILE."""
    token = os.environ.get("PLAY_ACCESS_TOKEN", "")
    if token:
        return token
    sa_path = os.environ.get("PLAY_SERVICE_ACCOUNT_FILE", "")
    if not sa_path:
        raise Refused("no Play credential: set PLAY_ACCESS_TOKEN or PLAY_SERVICE_ACCOUNT_FILE")
    sa = json.loads(Path(sa_path).read_text())

    def b64(b: bytes) -> str:
        return base64.urlsafe_b64encode(b).rstrip(b"=").decode()

    now = int(time.time())
    header = b64(json.dumps({"alg": "RS256", "typ": "JWT"}).encode())
    claims = b64(
        json.dumps(
            {
                "iss": sa["client_email"],
                "scope": "https://www.googleapis.com/auth/androidpublisher",
                "aud": sa.get("token_uri", "https://oauth2.googleapis.com/token"),
                "iat": now,
                "exp": now + 900,
            }
        ).encode()
    )
    with tempfile.NamedTemporaryFile("w", delete=True, dir=os.environ.get("RUNNER_TEMP")) as key:
        os.chmod(key.name, 0o600)
        key.write(sa["private_key"])
        key.flush()
        sig = subprocess.run(
            ["openssl", "dgst", "-sha256", "-sign", key.name], input=f"{header}.{claims}".encode(), capture_output=True, check=True
        ).stdout
    assertion = f"{header}.{claims}.{b64(sig)}"
    body = urllib.parse.urlencode({"grant_type": "urn:ietf:params:oauth:grant-type:jwt-bearer", "assertion": assertion}).encode()
    with urllib.request.urlopen(urllib.request.Request(sa.get("token_uri", "https://oauth2.googleapis.com/token"), data=body), timeout=60) as r:
        return json.loads(r.read())["access_token"]


# ── publisher ───────────────────────────────────────────────────────────────


@dataclass
class Outcome:
    status: str  # noop | published | pending
    writes: list[str]
    evidence: dict[str, Any]


class LedgerUnconfirmed(Refused):
    def __init__(self, outcome: Outcome, cause: Exception):
        super().__init__(f"Play committed but the final ledger write is unconfirmed: {cause}")
        self.outcome = outcome


def _codes(release: dict[str, Any]) -> set[int]:
    if "versionCodes" in release:
        return {int(c) for c in release.get("versionCodes", [])}
    return {int(a["versionCode"]) for a in release.get("activeArtifacts", []) if "versionCode" in a}


def converged(manifest: Manifest, view: dict[str, list[dict[str, Any]]]) -> bool:
    """Exact convergence on every target track: one release, exactly this code, published, this name.

    Release notes are not exposed by the edit-free release summary; they are set only on the write path.
    """
    for track in manifest.tracks:
        rels = view.get(track, [])
        if len(rels) != 1:
            return False
        r = rels[0]
        if not (
            _codes(r) == {manifest.version_code}
            and r.get("releaseLifecycleState") == "RELEASE_LIFECYCLE_STATE_PUBLISHED"
            and r.get("releaseName") == manifest.release_name
        ):
            return False
    return True


def _edit_converged(manifest: Manifest, tracks: dict[str, dict[str, Any]]) -> bool:
    """Inside an edit (TrackRelease is complete): exactly one completed release per target track with this code,
    name and notes."""
    want_notes = sorted((k, v) for k, v in manifest.release_notes.items())
    for track in manifest.tracks:
        rels = tracks.get(track, {}).get("releases", [])
        if len(rels) != 1:
            return False
        r = rels[0]
        notes = sorted((n.get("language"), n.get("text")) for n in r.get("releaseNotes", []))
        if not (
            _codes(r) == {manifest.version_code}
            and r.get("status") == "completed"
            and r.get("name") == manifest.release_name
            and notes == want_notes
        ):
            return False
    return True


def _snapshot(api: PlayApi, manifest: Manifest) -> tuple[dict[str, dict[str, Any]], str]:
    """Disposable edit: track state and the digest Play holds for this code. Deleted, never committed."""
    edit = api.edit_insert()
    try:
        tracks = {t["track"]: t for t in api.tracks_list(edit)}
        bundle = {int(b["versionCode"]): b for b in api.bundles_list(edit)}.get(manifest.version_code) or {}
    finally:
        api.edit_delete(edit)
    return tracks, bundle.get("sha256", "").lower()


def _edit_track_guard(manifest: Manifest, tracks: dict[str, dict[str, Any]]) -> None:
    """Inside an edit: target tracks exist, nothing is halted or staged, nothing serves a higher code."""
    for track in manifest.tracks:
        if track not in tracks:
            raise Refused(f"track {track} does not exist for {manifest.package}; check form-factor opt-in (runbook step 3)")
        for rel in tracks[track].get("releases", []):
            status = rel.get("status")
            if status == "halted":
                raise Pending(f"{track}: halted release {sorted(_codes(rel))}; only a higher-code fix naming the halt may change it")
            if status not in ("completed", "draft"):
                raise Refused(f"{track}: release status {status!r} on an internal track; reconcile by hand")
            higher = [c for c in _codes(rel) if c > manifest.version_code]
            if higher:
                raise Refused(f"{track} already holds higher code(s) {higher}; never demote")


def _validate_unsigned_digest(value: str | None) -> None:
    if value is not None and not re.fullmatch(r"[0-9a-f]{64}", value):
        raise Refused("unsigned sha256 must be 64 lowercase hex")


def publish(
    manifest: Manifest,
    aab: Path | None,
    ledger: Ledger,
    api: PlayApi,
    *,
    unsigned_sha256: str | None = None,
    dry_run: bool = False,
    verify: bool = False,
    now: str | None = None,
) -> Outcome:
    """Converge Play to the manifest. `aab` is the signed upload; `unsigned_sha256` is the reproducible identity.

    An upload signature carries a timestamp, so a rebuild of the same tag yields a new signed digest. The ledger
    therefore binds a code to its UNSIGNED digest plus the signed digest Play actually holds. A re-run with the
    same unsigned digest adopts the bundle already on Play and never uploads the new signature.
    """
    if dry_run and verify:
        raise Refused("dry run and verify exclude each other: verify opens an edit")
    _validate_unsigned_digest(unsigned_sha256)
    now = now or time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    pkg, code = manifest.package, manifest.version_code
    if manifest.bootstrap_only:
        raise Refused(f"{manifest.tag} is a bootstrap-only manifest: the bundle is uploaded by hand in Console (runbook step 5)")
    digest = sha256_file(aab) if aab is not None else None
    writes: list[str] = []

    boot = ledger.bootstrap_row(pkg)
    if boot is None:
        raise Refused(f"no verified bootstrap ledger row for {pkg}: complete runbook step 5 and seed-ledger first")
    if boot.get("state") != "committed":
        raise Refused("verified bootstrap must be in the committed state")
    if boot.get("tvSameCode") != "accepted" or boot.get("tracks") not in (["qa", "tv:qa"], ["tv:qa", "qa"]):
        raise Refused("verified bootstrap must record same-code acceptance on both tracks: qa,tv:qa")
    if version_for_tag(boot["tag"])[0] != boot["versionCode"]:
        raise Refused(f"version BASE changed since bootstrap: {boot['tag']} no longer maps to {boot['versionCode']}")
    row = ledger.get(pkg, code)
    if row is None:
        recorded = [r["versionCode"] for r in ledger.rows(pkg)]
        if recorded and max(recorded) >= code:
            raise Refused(f"{code} does not exceed the highest code in the ledger ({max(recorded)}); corrections need a new higher tag")
    if digest is None and not dry_run and not (
        row is not None and row.get("state") == "committed" and unsigned_sha256 and row.get("unsignedSha256") == unsigned_sha256
    ):
        raise Refused("no signed artifact: allowed only for a dry run or to re-verify a committed release of the same unsigned build")
    accepted = {digest} if digest else set()  # signed digests Play may hold for this code
    if row is not None:
        if row.get("tag") not in (None, manifest.tag):
            raise Refused(f"ledger binds {pkg}/{code} to tag {row['tag']}, manifest names {manifest.tag}")
        same_source = unsigned_sha256 is not None and row.get("unsignedSha256") == unsigned_sha256
        if row.get("unsignedSha256") and unsigned_sha256 and not same_source:
            raise Refused(f"ledger binds {pkg}/{code} to unsigned {row['unsignedSha256']}, build is {unsigned_sha256}")
        if digest is not None and row["sha256"] != digest and not same_source:
            raise Refused(f"ledger binds {pkg}/{code} to {row['sha256']}, artifact is {digest}: never replace a code")
        accepted = {row["sha256"]}
        # Preserve the known build identity only after the caller passes the artifact guards.
        if unsigned_sha256 is None:
            unsigned_sha256 = row.get("unsignedSha256")

    # 1. Edit-free read of every target track.
    remote: dict[str, list[dict[str, Any]]] = {t: api.releases_list(t) for t in manifest.tracks}
    for track, releases in remote.items():
        for rel in releases:
            if rel.get("releaseLifecycleState") in PENDING_STATES:
                raise Pending(f"{track}: release {rel.get('releaseName')!r} is {rel['releaseLifecycleState']}; read-only")
            higher = [c for c in _codes(rel) if c > code]
            if higher:
                raise Refused(f"{track} already serves higher code(s) {higher}; never demote")

    if not verify and converged(manifest, remote) and row is not None and row.get("state") == "committed" and (
        unsigned_sha256 is None or row.get("unsignedSha256") in (None, unsigned_sha256)
    ):
        # Identical re-run of a committed release: edit-free (ADR-0115: "exit without an edit"). `verify=True`
        # instead reads halt status, notes and Play's digest through a disposable edit. The summary cannot show a halt (halted releases
        # report PUBLISHED), but a halt only matters when writing, and this path writes nothing.
        return Outcome("noop", [], {"package": pkg, "versionCode": code, "playSha256": row["sha256"], "digestSource": "committed-ledger", "localSha256": digest,
                                    "tracks": list(manifest.tracks), "verification": "edit-free summary + committed ledger"})

    if converged(manifest, remote):
        if dry_run and not verify:
            # Read-only runs never open an edit (an edit insert invalidates any other open edit for the app).
            return Outcome("dry-run", [], {"package": pkg, "versionCode": code, "summaryConverged": True, "haltStatus": "unverified"})
        # Halted releases also report PUBLISHED; TrackRelease.status is only visible inside an edit. Read it
        # through a disposable edit that is deleted, never committed (no change to Play state).
        snap, held = _snapshot(api, manifest)
        _edit_track_guard(manifest, snap)
        if not _edit_converged(manifest, snap):
            raise Refused(f"{pkg}/{code} summary looks live but the track releases differ from the manifest: reconcile by hand")
        evidence = {"package": pkg, "versionCode": code, "playSha256": held, "localSha256": digest, "tracks": list(manifest.tracks)}
        if row is not None and row.get("state") == "committed":
            if held != row["sha256"]:
                raise Refused(f"Play holds {pkg}/{code} as {held}, ledger recorded {row['sha256']}: fail closed")
            return Outcome("noop", [], evidence)
        # Live remotely but the ledger missed the commit (job died after commit).
        if not held or held not in accepted:
            raise Refused(f"{pkg}/{code} is live but Play's bundle digest {held or 'missing'} is not {sorted(accepted)}: fail closed")
        ledger.put(
            {
                "package": pkg,
                "versionCode": code,
                "sha256": held,
                "unsignedSha256": unsigned_sha256,
                "tag": manifest.tag,
                "tracks": list(manifest.tracks),
                "state": "committed",
                "updatedAt": now,
                "bootstrap": False,
                "verified": True,
                "recoveredFromReadback": True,
            }
        )
        return Outcome("noop", [], {**evidence, "ledgerRecovered": True})

    if row is not None and row.get("state") == "committed":
        raise Refused(f"{pkg}/{code} is committed in the ledger but no longer converged on Play: ship a new higher tag")
    if dry_run:
        return Outcome("dry-run", [], {"package": pkg, "versionCode": code, "localSha256": digest, "wouldPublish": list(manifest.tracks)})
    if digest is None:
        raise Refused(f"{code} is not converged on every target track; a signed artifact is required")

    # 2. One edit: adopt or upload once, set only the target tracks, validate, commit.
    edit = api.edit_insert()
    committed = False
    try:
        _edit_track_guard(manifest, {t["track"]: t for t in api.tracks_list(edit)})
        bundles = {int(b["versionCode"]): b for b in api.bundles_list(edit)}
        existing = bundles.get(code)
        held = digest
        if existing is not None:
            held = existing.get("sha256", "").lower()
            if held not in accepted:
                raise Refused(f"Play already holds {pkg}/{code} with sha256 {held}, artifact/ledger allow {sorted(accepted)}")
        else:
            if bundles and max(bundles) >= code:
                raise Refused(f"{code} does not exceed Play's highest uploaded code {max(bundles)}")
            if row is not None and row["sha256"] != digest:
                raise Refused(f"Play does not show the recorded bundle for {pkg}/{code}: reconcile before retrying with a new signature")
            data = aab.read_bytes()
            if hashlib.sha256(data).hexdigest() != digest:
                raise Refused("signed bundle changed before upload")
            # Durable intent BEFORE the upload: if the runner dies after Play stores the bundle, a retry (which
            # re-signs, so has a new signed digest) still recognises this digest through the ledger.
            ledger.put(
                {
                    "package": pkg,
                    "versionCode": code,
                    "sha256": digest,
                    "unsignedSha256": unsigned_sha256,
                    "tag": manifest.tag,
                    "tracks": list(manifest.tracks),
                    "state": "uploading",
                    "updatedAt": now,
                    "bootstrap": False,
                    "verified": False,
                }
            )
            uploaded = api.bundles_upload(edit, data)
            writes.append("upload")
            if int(uploaded.get("versionCode", -1)) != code or uploaded.get("sha256", "").lower() != digest:
                raise Refused(f"upload returned {uploaded.get('versionCode')}/{uploaded.get('sha256')}, expected {code}/{digest}")
        row = {
            "package": pkg,
            "versionCode": code,
            "sha256": held,
            "unsignedSha256": unsigned_sha256,
            "tag": manifest.tag,
            "tracks": list(manifest.tracks),
            "state": "uploaded",
            "editId": edit,
            "updatedAt": now,
            "bootstrap": False,
            "verified": True,
        }
        ledger.put(row)

        for track in manifest.tracks:
            body = {
                "track": track,
                "releases": [
                    {
                        "name": manifest.release_name,
                        "versionCodes": [str(code)],
                        "status": manifest.status,
                        "releaseNotes": [{"language": k, "text": v} for k, v in sorted(manifest.release_notes.items())],
                    }
                ],
            }
            api.track_update(edit, track, body)
            writes.append(f"track:{track}")
        api.edit_validate(edit)
        try:
            api.edit_commit(edit)
            writes.append("commit")
            committed = True
        except Exception as exc:  # timeout or server error after commit: re-read before deciding
            # An explicit 4xx is Play refusing the commit. It is never promoted by a readback that may show
            # somebody else's identical release (408 is a timeout, so its outcome is unknown).
            if isinstance(exc, PlayHttpError) and 400 <= exc.status < 500 and exc.status != 408:
                raise Refused(f"Play refused the commit: {exc}") from exc
            # Ambiguous: accept only if every target track now serves exactly this code, published, under this
            # release name. We reached commit only because at least one track was not in that state before.
            # Ambiguous: promote only if a fresh snapshot shows exactly the intended releases, nothing halted,
            # and Play holding the very digest this run uploaded or adopted.
            after = {t: api.releases_list(t) for t in manifest.tracks}
            confirmed = False
            if converged(manifest, after):
                snap, now_held = _snapshot(api, manifest)
                try:
                    _edit_track_guard(manifest, snap)
                except Pending as halted:  # writes were sent: never report this as a clean pending exit
                    raise Refused(f"commit unconfirmed after writes {writes}: {halted}") from exc
                confirmed = _edit_converged(manifest, snap) and now_held == held
            if confirmed:
                writes.append("commit(confirmed-by-readback)")
                committed = True
            else:
                raise Refused(f"commit failed and readback does not show {code}: {exc}") from exc
        row.update({"state": "committed", "updatedAt": now})
        evidence = {
            "package": pkg, "versionCode": code, "playSha256": held, "localSha256": digest,
            "tracks": list(manifest.tracks), "editId": edit,
        }
        try:
            ledger.put(row)
        except Exception as exc:  # Play committed: retain evidence even if the sync helper returns malformed text.
            raise LedgerUnconfirmed(Outcome("play-committed-ledger-unconfirmed", writes, evidence), exc) from exc
        return Outcome("published", writes, evidence)
    finally:
        if not committed:
            try:
                api.edit_delete(edit)
            except Exception:
                pass


def inventory(api: PlayApi, package: str, tracks: list[str]) -> dict[str, Any]:
    """Read-only: bundles and tracks through a disposable edit that is validated and deleted, never committed."""
    edit = api.edit_insert()
    try:
        bundles = [{"versionCode": int(b["versionCode"]), "sha256": b.get("sha256")} for b in api.bundles_list(edit)]
        track_rows = api.tracks_list(edit)
        api.edit_validate(edit)
    finally:
        api.edit_delete(edit)
    return {
        "package": package,
        "bundles": bundles,
        "tracks": track_rows,
        "releases": {t: api.releases_list(t) for t in tracks},
        "disposableEdit": "inserted, validated, deleted",
    }


# ── CLI ─────────────────────────────────────────────────────────────────────


def open_cli_ledger(ledger_dir: Path, helper: str) -> tuple[Ledger, str]:
    """The ledger of a dedicated checkout, made fresh before every read and pushed after every write.

    Returns the ledger and the checkout root. Only the helper packaged beside this file is accepted, by its
    absolute path, and it runs from the checkout root, which must not be reached through a link.
    """
    if helper != str(LEDGER_HELPER) or LEDGER_HELPER.is_symlink() or not LEDGER_HELPER.is_file():
        raise Refused(f"--ledger-sync must be the packaged helper {LEDGER_HELPER}")
    path = ledger_fs.absolute(ledger_dir)
    root, leaf = os.path.split(path)
    if leaf != "ledger":
        raise Refused(f"--ledger must be the ledger/ directory of a ledger checkout, got {path}")
    try:
        root_fd = ledger_fs.open_dir(root)  # held for the life of the process: identity pins the checkout
    except FileNotFoundError:
        raise Refused(f"ledger checkout {root} does not exist") from None

    def run(*args: str) -> str:
        ledger_fs.require_same(root, root_fd)
        # Enter the held descriptor, not the path: a swap after the check must not redirect `reset` and `clean`.
        done = subprocess.run([helper, *args], preexec_fn=lambda: os.fchdir(root_fd), capture_output=True, text=True)
        sys.stderr.write(done.stderr)  # stdout stays machine-readable
        if done.returncode != 0:
            raise Refused(f"ledger {args[0]} failed: {done.stderr.strip()}")
        ledger_fs.require_same(root, root_fd)
        return done.stdout.strip()

    head = run("check")

    def check() -> None:
        now = run("check")
        if now != head:
            raise Refused(f"the ledger moved during this run ({head} -> {now}): stop and re-read")

    def sync(row: dict[str, Any]) -> None:
        nonlocal head
        digest = hashlib.sha256(Ledger.encode(row)).hexdigest()
        head = run("sync", f"{row['package']}/{row['versionCode']} {row['state']}", digest)

    def committed(package: str) -> dict[str, str]:
        rows = {}
        for line in run("list", head, package).splitlines():
            meta, _, file = line.partition("\t")
            if file.endswith(".json"):
                rows[file.rpartition("/")[2]] = meta.split()[2]
        return rows

    return Ledger(Path(path), sync, check, committed), root


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    v = sub.add_parser("version")
    v.add_argument("--tag", required=True)
    c = sub.add_parser("check-tag")
    c.add_argument("--tag", required=True)
    c.add_argument("--repo", default=".")
    c.add_argument("--main-ref", default="origin/main")
    p = sub.add_parser("publish")
    p.add_argument("--manifest", required=True, type=Path)
    p.add_argument("--aab", type=Path, help="signed AAB; omit only to re-verify a committed release")
    p.add_argument("--ledger", required=True, type=Path)
    p.add_argument("--tag")
    p.add_argument("--package", default=EXPECTED_PACKAGE, help="release target; the manifest must name it")
    p.add_argument("--unsigned-sha256", help="reproducible identity of the bundle before signing")
    p.add_argument("--dry-run", action="store_true", help="read Play summaries without an edit; cannot verify halt status or bundle digest")
    p.add_argument(
        "--verify", action="store_true",
        help="not read-only: can publish if tracks differ; on a converged release a disposable edit checks halt status, notes and digest",
    )
    p.add_argument("--evidence", type=Path)
    p.add_argument("--ledger-sync", required=True, help="absolute path of the packaged ledger-sync.sh")
    s = sub.add_parser("seed-ledger")
    s.add_argument("--ledger", required=True, type=Path)
    s.add_argument("--package", required=True)
    s.add_argument("--tag", required=True)
    s.add_argument("--sha256", required=True, help="signed bootstrap AAB as uploaded in Console")
    s.add_argument("--unsigned-sha256", help="unsigned digest of the bootstrap build, when built by CI")
    s.add_argument("--signer-sha256", required=True)
    s.add_argument("--tracks", required=True, help="comma-separated, as read back in Console")
    s.add_argument("--console-state", required=True)
    s.add_argument("--tv-same-code", choices=["accepted", "shared-track"], required=True)
    s.add_argument("--ledger-sync", required=True, help="absolute path of the packaged ledger-sync.sh")
    ls_ = sub.add_parser("ledger-status", help="print the committed ledger row for a tag, if any")
    ls_.add_argument("--ledger", required=True, type=Path)
    ls_.add_argument("--package", required=True)
    ls_.add_argument("--tag", required=True)
    i = sub.add_parser("inventory")
    i.add_argument("--package", required=True)
    i.add_argument("--tracks", default="qa,tv:qa")
    args = ap.parse_args(argv)
    if args.cmd == "publish" and args.dry_run and args.verify:
        ap.error("--dry-run and --verify exclude each other")

    try:
        if args.cmd == "version":
            code, name = version_for_tag(args.tag)
            print(json.dumps({"versionCode": code, "versionName": name}))
        elif args.cmd == "check-tag":
            print(json.dumps(check_tag(args.tag, Path(args.repo), args.main_ref)))
        elif args.cmd == "publish":
            manifest = Manifest.load(args.manifest, args.tag, args.package)
            ledger, checkout = open_cli_ledger(args.ledger, args.ledger_sync)
            # Reserved before any ledger or Play write, so an unusable evidence path stops the run early.
            evidence = ledger_fs.Evidence(args.evidence, checkout) if args.evidence else None
            try:
                api = HttpPlayApi(manifest.package, access_token_from_env())
                exit_code = EXIT_OK
                try:
                    out = publish(
                        manifest, args.aab, ledger, api, unsigned_sha256=args.unsigned_sha256, dry_run=args.dry_run, verify=args.verify
                    )
                except LedgerUnconfirmed as exc:
                    out = exc.outcome
                    exit_code = EXIT_REFUSED
                    print("refused: Play committed but the final ledger write is unconfirmed; reconcile before retry", file=sys.stderr)
                result = {"status": out.status, "writes": out.writes, **out.evidence}
                print(json.dumps(result))
                if evidence is not None:
                    evidence.write((json.dumps(result, indent=2) + "\n").encode())
                return exit_code
            finally:
                if evidence is not None:
                    evidence.close()
        elif args.cmd == "seed-ledger":
            if args.package != EXPECTED_PACKAGE:
                raise Refused(f"bootstrap package must be {EXPECTED_PACKAGE}")
            tracks = args.tracks.split(",")
            if len(set(tracks)) != len(tracks) or not set(tracks) <= ALLOWED_TRACKS:
                raise Refused("bootstrap tracks must be unique internal tracks")
            if args.tv_same_code != "accepted":
                raise Refused("shared-track bootstrap is not supported for this app's separate internal tracks")
            if set(tracks) != ALLOWED_TRACKS:
                raise Refused("separate TV acceptance requires both tracks: qa,tv:qa")
            if not args.console_state.strip():
                raise Refused("bootstrap requires the observed Console state")
            _validate_unsigned_digest(args.unsigned_sha256)
            if not re.fullmatch(r"[0-9a-f]{64}", args.sha256) or not re.fullmatch(r"([0-9A-F]{2}:){31}[0-9A-F]{2}", args.signer_sha256):
                raise Refused("sha256 must be 64 lowercase hex; signer as colon-separated uppercase SHA-256")
            code, _ = version_for_tag(args.tag)
            ledger, _ = open_cli_ledger(args.ledger, args.ledger_sync)
            if ledger.get(args.package, code) is not None:
                raise Refused(f"ledger already holds {args.package}/{code}")
            ledger.put(
                {
                    "package": args.package,
                    "versionCode": code,
                    "sha256": args.sha256,
                    "unsignedSha256": args.unsigned_sha256,
                    "tag": args.tag,
                    "signerSha256": args.signer_sha256,
                    "tracks": tracks,
                    "consoleState": args.console_state,
                    "tvSameCode": args.tv_same_code,
                    "state": "committed",
                    "bootstrap": True,
                    "verified": True,
                    "updatedAt": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
                }
            )
        elif args.cmd == "ledger-status":
            code, _ = version_for_tag(args.tag)
            ledger, _ = open_cli_ledger(args.ledger, str(LEDGER_HELPER))
            print(json.dumps(ledger.get(args.package, code)))
        elif args.cmd == "inventory":
            api = HttpPlayApi(args.package, access_token_from_env())
            print(json.dumps(inventory(api, args.package, args.tracks.split(",")), indent=2))
    except Pending as exc:
        print(json.dumps({"status": "pending", "reason": str(exc), "writes": []}))
        return EXIT_PENDING
    except (Refused, PlayHttpError) as exc:
        print(f"refused: {exc}", file=sys.stderr)
        return EXIT_REFUSED
    return EXIT_OK


if __name__ == "__main__":
    sys.exit(main())
