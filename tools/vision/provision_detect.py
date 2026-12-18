"""Provision the pinned YOLOX-Tiny ONNX artifact after explicit network invocation."""
from __future__ import annotations

import argparse
import hashlib
import os
from pathlib import Path
import tempfile
import urllib.request

try:
    from .detect import MODEL_FILENAME, MODEL_SHA256, MODEL_URL, MODEL_LICENSE
except ImportError:
    from detect import MODEL_FILENAME, MODEL_SHA256, MODEL_URL, MODEL_LICENSE


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def provision(model_dir: Path) -> Path:
    """Download the immutable HF revision, verify bytes, then atomically publish."""
    model_dir.mkdir(parents=True, exist_ok=True)
    target = model_dir / MODEL_FILENAME
    if target.exists():
        if sha256(target) == MODEL_SHA256:
            return target
        raise ValueError(f"existing model has unexpected SHA-256: {target}")
    fd, temp_name = tempfile.mkstemp(prefix=".yolox-tiny-", suffix=".part", dir=model_dir)
    os.close(fd)
    temporary = Path(temp_name)
    try:
        request = urllib.request.Request(MODEL_URL, headers={"User-Agent": "conspect-vision-provisioner/1"})
        with urllib.request.urlopen(request, timeout=60) as response, temporary.open("wb") as output:
            while chunk := response.read(1024 * 1024):
                output.write(chunk)
            output.flush()
            os.fsync(output.fileno())
        actual = sha256(temporary)
        if actual != MODEL_SHA256:
            raise ValueError(f"download SHA-256 mismatch: expected {MODEL_SHA256}, got {actual}")
        os.replace(temporary, target)
        return target
    finally:
        temporary.unlink(missing_ok=True)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("model_dir", type=Path)
    args = parser.parse_args()
    path = provision(args.model_dir)
    print(f"Verified {path} SHA-256 {MODEL_SHA256}; license {MODEL_LICENSE}")


if __name__ == "__main__":
    main()
