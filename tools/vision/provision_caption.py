"""Provision pinned SmolVLM ONNX files and verify each SHA-256 digest."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import tempfile
import urllib.request

try:
    from .caption import ARTIFACTS, MODEL_ID, REVISION, _manifest, _verify
except ImportError:
    from caption import ARTIFACTS, MODEL_ID, REVISION, _manifest, _verify

BASE = f"https://huggingface.co/{MODEL_ID}/resolve/{REVISION}/"
REMOTE_NAMES = {
    "vision_encoder.onnx": "onnx/vision_encoder_q4.onnx",
    "embed_tokens.onnx": "onnx/embed_tokens_q4.onnx",
    "decoder_model_merged_q4.onnx": "onnx/decoder_model_merged_q4f16.onnx",
    "tokenizer.json": "tokenizer.json",
    "preprocessor_config.json": "preprocessor_config.json",
    "config.json": "config.json",
}


def provision(destination: Path) -> None:
    destination.mkdir(parents=True, exist_ok=True)
    if destination.is_symlink():
        raise ValueError("model destination must not be a symlink")
    for filename, remote in REMOTE_NAMES.items():
        target = destination / filename
        if target.is_file():
            digest = hashlib.sha256(target.read_bytes()).hexdigest()
            if digest == ARTIFACTS[filename]:
                continue
            raise ValueError(f"existing artifact has unexpected digest: {filename}")
        request = urllib.request.Request(BASE + remote, headers={"User-Agent": "conspect-caption-provisioner/1"})
        fd, tempname = tempfile.mkstemp(prefix=f".{filename}.", dir=destination)
        try:
            digest = hashlib.sha256()
            with os.fdopen(fd, "wb") as out, urllib.request.urlopen(request, timeout=60) as response:
                while block := response.read(1024 * 1024):
                    out.write(block)
                    digest.update(block)
            if digest.hexdigest() != ARTIFACTS[filename]:
                raise ValueError(f"download digest mismatch: {filename}")
            os.replace(tempname, target)
        finally:
            if os.path.exists(tempname):
                os.unlink(tempname)
    manifest = destination / "caption.json"
    manifest.write_text(json.dumps(_manifest(), indent=2) + "\n", encoding="utf-8")
    _verify(destination)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("destination", type=Path)
    provision(parser.parse_args().destination)
