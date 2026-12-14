#!/usr/bin/env python3
"""Provision Cactus vision artifacts, verifying all remote bytes before install.

Requires Python 3.11+, pip, and network access only during this explicit step.
Inference is strictly offline. Models are never downloaded by models.py.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
import tempfile
import urllib.request

CACTUS_VERSION = "4.2.2"
RUNTIME_WHEEL_SHA256 = "b4dd0d35c755825046cb35590f340d55acdae2b1521dccc571349049446a5944"
MODEL_REVISIONS = {
    "mirage.cact": ("Cactus-Compute/mirage", "3d03cee88c0acbe4e71b94b567ab14e6e55f40c9",
                     "4249a0f7515272ff76b9414bec17d7e7daf84b15b66c7fb4f17fce1e66f9f237"),
    "needle3.cact": ("Cactus-Compute/needle3", "c95d25b4efa1e9601e785d92438e4ade0dbddbf8",
                      "c9d915eca282ed42d1a09b143b592adb4cc6744ffe2d294adf5cfc5548170c38"),
}
MAX_DOWNLOAD = 100 * 1024 * 1024


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def fetch(url: str, destination: Path, expected: str) -> None:
    destination.parent.mkdir(parents=True, exist_ok=True)
    fd, temporary = tempfile.mkstemp(prefix=".download-", dir=destination.parent)
    try:
        digest, total = hashlib.sha256(), 0
        with os.fdopen(fd, "wb") as output, urllib.request.urlopen(url, timeout=60) as response:
            while chunk := response.read(1024 * 1024):
                total += len(chunk)
                if total > MAX_DOWNLOAD:
                    raise ValueError("download exceeds configured size limit")
                digest.update(chunk)
                output.write(chunk)
        if digest.hexdigest() != expected:
            raise ValueError(f"SHA-256 mismatch for {destination.name}")
        os.replace(temporary, destination)
    finally:
        if os.path.exists(temporary):
            os.unlink(temporary)


def wheel_filename() -> str:
    if sys.platform.startswith("linux"):
        libc, _ = platform.libc_ver()
        arch = platform.machine().lower()
        if libc != "glibc" or arch not in ("x86_64", "amd64"):
            raise RuntimeError("installer currently supports glibc Linux x86_64 only; use a platform-appropriate audited runtime wheel")
        return "cactus_runtime-4.2.2-py3-none-manylinux2014_x86_64.whl"
    raise RuntimeError("installer currently supports glibc Linux x86_64 only")


def install(model_dir: Path, python: str = sys.executable, runtime_wheel: Path | None = None) -> None:
    if sys.version_info < (3, 11):
        raise RuntimeError("Python 3.11 or newer is required")
    model_dir.mkdir(parents=True, exist_ok=True)
    wheel = wheel_filename()
    wheel_path = Path(runtime_wheel).resolve(strict=True) if runtime_wheel else None
    # cactus-runtime is an attached release wheel, not a standalone PyPI project.
    if wheel_path is None or wheel_path.name != wheel or sha256(wheel_path) != RUNTIME_WHEEL_SHA256:
        raise RuntimeError(f"supply the checksum-pinned {wheel} via --runtime-wheel")
    subprocess.run([python, "-m", "pip", "install", "--no-deps", "--no-index", str(wheel_path)], check=True)
    subprocess.run([python, "-m", "pip", "install", "--require-hashes", "-r",
                    str(Path(__file__).with_name("requirements.lock"))], check=True)
    for filename, (repo, revision, digest) in MODEL_REVISIONS.items():
        path = model_dir / filename
        if path.is_file() and sha256(path) == digest:
            continue
        url = f"https://huggingface.co/{repo}/resolve/{revision}/{filename}?download=true"
        fetch(url, path, digest)
    verify(model_dir)


def verify(model_dir: Path) -> None:
    for filename, (_, _, digest) in MODEL_REVISIONS.items():
        path = model_dir / filename
        if not path.is_file() or sha256(path) != digest:
            raise ValueError(f"missing or invalid model artifact: {filename}")
    try:
        os.environ["CACTUS_TELEMETRY"] = "0"
        from cactus import __version__ as client_version
        from importlib.metadata import version
        client_metadata = version("cactus-compute")
        runtime_metadata = version("cactus-runtime")
    except Exception as exc:
        raise RuntimeError("install the pinned cactus packages before verifying") from exc
    if client_version != CACTUS_VERSION or client_metadata != CACTUS_VERSION or runtime_metadata != CACTUS_VERSION:
        raise RuntimeError(f"Cactus package/runtime mismatch: client={client_version}, client metadata={client_metadata}, runtime={runtime_metadata}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--model-dir", type=Path, required=True)
    parser.add_argument("--python", default=sys.executable, help="Python interpreter receiving pinned packages")
    parser.add_argument("--runtime-wheel", type=Path,
                        help="checksum-pinned cactus-runtime 4.2.2 wheel (required for install mode)")
    parser.add_argument("--verify-only", action="store_true")
    args = parser.parse_args()
    if args.verify_only:
        verify(args.model_dir)
    else:
        if args.runtime_wheel is None:
            parser.error("--runtime-wheel is required unless --verify-only is set")
        install(args.model_dir, args.python, args.runtime_wheel)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
