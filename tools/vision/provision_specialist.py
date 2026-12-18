"""Verify and install the pinned YuNet model; no runtime downloads."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import tempfile

MODEL_NAME = "face_detection_yunet_2023mar.onnx"
MODEL_SHA256 = "8f2383e4dd3cfbb4553ea8718107fc0423210dc964f9f4280604804ed2552fa4"
SOURCE = "https://github.com/opencv/opencv_zoo/blob/f12e12798e8314f7c074a6656816c048dcc95b7a/models/face_detection_yunet/face_detection_yunet_2023mar.onnx"
LICENSE = "MIT; OpenCV Zoo model card (YuNet)"
LICENSE_SOURCE = "https://github.com/opencv/opencv_zoo/blob/f12e12798e8314f7c074a6656816c048dcc95b7a/models/face_detection_yunet/LICENSE"


def _digest(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for block in iter(lambda: f.read(1024 * 1024), b""):
            h.update(block)
    return h.hexdigest()


def provision(source: Path, model_dir: Path) -> Path:
    source, model_dir = Path(source), Path(model_dir)
    actual = _digest(source)
    if actual != MODEL_SHA256:
        raise ValueError(f"SHA-256 mismatch for {source}: {actual}")
    model_dir.mkdir(parents=True, exist_ok=True)
    target = model_dir / MODEL_NAME
    with tempfile.NamedTemporaryFile(dir=model_dir, delete=False) as f:
        staged = Path(f.name)
    try:
        shutil.copyfile(source, staged)
        if _digest(staged) != MODEL_SHA256:
            raise ValueError("SHA-256 changed while provisioning")
        os.replace(staged, target)
    finally:
        staged.unlink(missing_ok=True)
    manifest = {
        "model": MODEL_NAME,
        "sha256": MODEL_SHA256,
        "source": SOURCE,
        "license": LICENSE,
        "license_provenance": LICENSE_SOURCE,
        "purpose": "face bounding-box detection only; no identity recognition",
    }
    tmp = model_dir / "manifest.json.tmp"
    tmp.write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    os.replace(tmp, model_dir / "manifest.json")
    return model_dir


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path, help="operator-supplied YuNet ONNX file")
    parser.add_argument("model_dir", type=Path)
    args = parser.parse_args()
    print(provision(args.source, args.model_dir))


if __name__ == "__main__":
    main()
