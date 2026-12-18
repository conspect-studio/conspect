#!/usr/bin/env python3
"""Explicit, checksum-verified provisioning for PP-OCRv5 ONNX OCR models.

Models: Apache-2.0 PP-OCRv5 conversion, monkt/paddleocr-onnx immutable HF revision.
Source models: PaddlePaddle/PaddleOCR (Apache-2.0). This script downloads no weights
at inference time; all bytes are hash-checked before atomically publishing.
"""
from __future__ import annotations

import argparse
import hashlib
import os
from pathlib import Path
import tempfile
import urllib.request

REVISION = "7b02d0a30a07ba2b92ad1ff5a8941ae2c633de65"
REPOSITORY = "monkt/paddleocr-onnx"
ARTIFACTS = {
    "det.onnx": ("detection/v5/det.onnx", "61824840edf6e74581898930b8091b1b2318f4b2705a2e8a40ad3de7ac480133", 90_000_000),
    "rec.onnx": ("languages/english/rec.onnx", "4e16deb22c4da6468bdca539b2cd3c8687825538b67109177c47d359ab994cd7", 8_000_000),
    "dict.txt": ("languages/english/dict.txt", "e025a66d31f327ba0c232e03f407ae8d105e1e709e7ccb3f408aa778c24e70d6", 2_000),
}

def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def download(relative: str, destination: Path, expected: str, limit: int) -> None:
    destination.parent.mkdir(parents=True, exist_ok=True)
    url = f"https://huggingface.co/{REPOSITORY}/resolve/{REVISION}/{relative}?download=true"
    fd, name = tempfile.mkstemp(prefix=".ocr-download-", dir=destination.parent)
    try:
        digest, total = hashlib.sha256(), 0
        with os.fdopen(fd, "wb") as out, urllib.request.urlopen(url, timeout=90) as response:
            while chunk := response.read(1024 * 1024):
                total += len(chunk)
                if total > limit:
                    raise ValueError(f"artifact exceeds size limit: {relative}")
                digest.update(chunk)
                out.write(chunk)
            out.flush()
            os.fsync(out.fileno())
        if digest.hexdigest() != expected:
            raise ValueError(f"SHA-256 mismatch downloading {relative}")
        os.replace(name, destination)
    finally:
        if os.path.exists(name):
            os.unlink(name)


def install(model_dir: Path) -> None:
    model_dir.mkdir(parents=True, exist_ok=True)
    for filename, (relative, expected, limit) in ARTIFACTS.items():
        dest = model_dir / filename
        if not dest.is_file() or sha256(dest) != expected:
            download(relative, dest, expected, limit)
    for filename, (_, expected, _) in ARTIFACTS.items():
        if sha256(model_dir / filename) != expected:
            raise ValueError(f"invalid OCR artifact after installation: {filename}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("model_dir", type=Path)
    args = parser.parse_args()
    install(args.model_dir)
    print(f"verified PP-OCRv5 model artifacts in {args.model_dir}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
