"""Offline, optional Cactus-backed image description and text embeddings.

Artifacts are provisioned explicitly with ``python tools/vision/install.py``.
This module never downloads weights or attempts network access.
"""
from __future__ import annotations

import io
import math
import os
from pathlib import Path
import struct
from typing import Any

from PIL import Image, ImageOps, UnidentifiedImageError

MAX_JPEG_BYTES = 16 * 1024 * 1024
MAX_IMAGE_PIXELS = 40_000_000
MAX_LABELS = 64
MAX_LABEL_LENGTH = 128
MAX_TEXT_LENGTH = 32_768
EMBEDDING_DIMENSION = 3072
VERSION = "cactus-4.2.2-mirage-4249a0f7-needle3-c9d915ec"


def _text(value: Any, limit: int = 512) -> str:
    if not isinstance(value, str):
        return ""
    return value[:limit].replace("\x00", "").strip()


def _score(value: Any) -> float:
    try:
        number = float(value)
    except (TypeError, ValueError, OverflowError):
        return 0.0
    return min(1.0, max(0.0, number)) if math.isfinite(number) else 0.0


def _bbox(value: Any) -> list[int]:
    if not isinstance(value, (list, tuple)) or len(value) != 4:
        return [0, 0, 0, 0]
    try:
        coords = [min(1000, max(0, round(float(part)))) for part in value]
    except (TypeError, ValueError, OverflowError):
        return [0, 0, 0, 0]
    return [min(coords[0], coords[2]), min(coords[1], coords[3]),
            max(coords[0], coords[2]), max(coords[1], coords[3])]


def _polygon(value: Any) -> list[list[float]]:
    """Convert flat x/y vertex coordinates to one or more normalized rings."""
    if isinstance(value, list) and value and isinstance(value[0], list):
        raw_components = value[:16]
    elif isinstance(value, list):
        raw_components = [value]
    else:
        return []
    components: list[list[float]] = []
    for component in raw_components:
        if not isinstance(component, list) or len(component) < 6 or len(component) % 2 or len(component) > 4096:
            continue
        try:
            points = [min(1000.0, max(0.0, float(x))) for x in component]
        except (TypeError, ValueError, OverflowError):
            continue
        if all(math.isfinite(x) for x in points):
            components.append(points)
    return components


def _string_map(value: Any) -> dict[str, str]:
    if not isinstance(value, dict):
        return {}
    return {_text(k, 80): _text(v, 256) for k, v in list(value.items())[:64]
            if _text(k, 80) and isinstance(v, str)}


class Models:
    """Load verified local Mirage and Needle weights; inference is offline."""

    VERSION = VERSION

    def __init__(self, model_dir: Path):
        if __import__("sys").version_info < (3, 11):
            raise RuntimeError("Python 3.11 or newer is required")
        self.model_dir = Path(model_dir).resolve(strict=True)
        if __package__:
            from .install import verify
        else:
            from install import verify
        os.environ["CACTUS_TELEMETRY"] = "0"
        verify(self.model_dir)

        # Set these before Cactus imports Hugging Face Hub or initializes native
        # runtime; explicit absolute weight paths and this guard prevent network.
        os.environ["HF_HUB_OFFLINE"] = "1"
        os.environ["TRANSFORMERS_OFFLINE"] = "1"
        os.environ["CACTUS_MIRAGE_WEIGHTS"] = str(self.model_dir / "mirage.cact")
        os.environ["CACTUS_NEEDLE_WEIGHTS"] = str(self.model_dir / "needle3.cact")
        import cactus
        from cactus.agent import fetch
        from cactus.agent import runtime

        # Runtime library and both models must already be provisioned locally.
        fetch.ENGINE_VERSION = "4.2.2"
        self._forbid_fetch(fetch)
        lib_path = Path(runtime._library_path("mirage"))
        if not lib_path.is_file():
            raise FileNotFoundError("Cactus native runtime is not installed; run tools/vision/install.py")
        cactus.set_threads(2)
        # The service is single-flight. Verify both artifacts at startup, but
        # do not load weights or start the Needle subprocess for plain reads.
        self._mirage = None
        self._needle = None
        if cactus.__version__ != "4.2.2":
            raise RuntimeError(f"unsupported cactus-compute version {cactus.__version__}")

    @staticmethod
    def _forbid_fetch(fetch: Any) -> None:
        def offline(*args: Any, **kwargs: Any) -> Any:
            raise RuntimeError("Cactus attempted a network artifact fetch; inference is offline")
        fetch.fetch_weights = offline
        fetch.fetch_library = offline
        fetch.fetch_checkpoint = offline
        fetch._manifest = offline
        fetch._artifact = offline
        fetch._register_download = offline

    def describe(self, jpeg: bytes, labels: list[str], *, fields=False, language="en", skip_ocr=False) -> dict[str, Any]:
        if not isinstance(jpeg, bytes) or not jpeg or len(jpeg) > MAX_JPEG_BYTES:
            raise ValueError(f"jpeg must be nonempty bytes no larger than {MAX_JPEG_BYTES}")
        if not isinstance(labels, list) or len(labels) > MAX_LABELS or any(
                not isinstance(label, str) or not label.strip() or len(label) > MAX_LABEL_LENGTH
                for label in labels):
            raise ValueError("labels must be a list of at most 64 nonempty strings (128 chars each)")
        try:
            with Image.open(io.BytesIO(jpeg)) as im:
                if im.format != "JPEG":
                    raise ValueError("input must be JPEG")
                if im.width * im.height > MAX_IMAGE_PIXELS:
                    raise ValueError("image exceeds pixel limit")
                # Pillow 13 supports an in-place EXIF transpose. Avoid its
                # unconditional copy (including the no-EXIF case) before RGB
                # conversion and packing the pixels once for both wrapper calls.
                ImageOps.exif_transpose(im, in_place=True)
                image = im if im.mode == "RGB" else im.convert("RGB")
                width, height = image.size
                packed = image.tobytes()
        except (UnidentifiedImageError, OSError) as exc:
            raise ValueError("invalid JPEG image") from exc
        if self._mirage is None:
            from cactus import Mirage
            self._mirage = Mirage(weights=self.model_dir / "mirage.cact")
        raw = self._mirage.describe(
            packed, width=width, height=height, max_objects=24, max_text_lines=24,
            max_tokens=512, mask_format="polygons", language=language,
            sections=["scene", "objects", "relations", "events"] if skip_ocr else
                     ["scene", "objects", "text", "relations", "events"],
        )
        if not isinstance(raw, dict):
            raw = {}
        classification = None
        form = {}
        schema = {}
        if labels:
            schema["classification"] = {"enum": labels}
        if fields:
            schema["headline"] = {"type": "string"}
            schema["people"] = {"type": "integer", "minimum": 0, "maximum": 32}
        if schema:
            choices = self._mirage.extract(packed, schema, width=width, height=height)
            if isinstance(choices, dict) and isinstance(choices.get("form"), dict):
                form = choices["form"]
        if labels:
            picked = form.get("classification", {}) if isinstance(form, dict) else {}
            if isinstance(picked, str):
                picked = {"value": picked}
            picked = picked if isinstance(picked, dict) else {}
            probs = picked.get("probabilities", {})
            probabilities = ({label: _score(probs.get(label, 0)) for label in labels}
                             if isinstance(probs, dict) else {label: 0.0 for label in labels})
            value = picked.get("value")
            classification = {"value": value if isinstance(value, str) and value in labels else None,
                              "probabilities": probabilities}
        objects = []
        for index, obj in enumerate(raw.get("objects", [])[:512] if isinstance(raw.get("objects"), list) else [], 1):
            if not isinstance(obj, dict):
                continue
            desc = obj.get("description", {})
            attrs = _string_map(desc)
            attrs.update(_string_map(obj.get("attributes")))
            if isinstance(obj.get("position"), str):
                attrs.setdefault("position", _text(obj["position"], 120))
            polygon = _polygon(obj.get("mask"))
            objects.append({"id": int(obj.get("id", index)) if str(obj.get("id", index)).isdigit() else index,
                            "name": _text(obj.get("name"), 160),
                            "bbox": _bbox(obj.get("bbox")),
                            "score": _score(obj.get("score")), "mask": polygon,
                            "attributes": attrs})
        text = []
        for entry in raw.get("text", [])[:512] if isinstance(raw.get("text"), list) else []:
            if isinstance(entry, dict) and isinstance(entry.get("string"), str):
                text.append({"string": _text(entry["string"], 512),
                             "bbox": _bbox(entry.get("bbox")),
                             "score": _score(entry.get("score"))})
        scene = _string_map(raw.get("scene"))
        relations = []
        ids = {obj["id"] for obj in objects}
        for rel in raw.get("relations", [])[:512] if isinstance(raw.get("relations"), list) else []:
            if isinstance(rel, dict):
                try:
                    subject, object_id = int(rel["subject"]), int(rel["object"])
                except (KeyError, ValueError, TypeError):
                    continue
                if subject in ids and object_id in ids:
                    relations.append({"subject": subject, "predicate": _text(rel.get("predicate"), 120),
                                      "object": object_id})
        events = [_text(item, 240) for item in raw.get("events", [])[:64]
                  if isinstance(item, str)] if isinstance(raw.get("events"), list) else []
        summary_parts = ["; ".join(f"{k}: {v}" for k, v in scene.items())]
        if text:
            summary_parts.append("OCR: " + " | ".join(item["string"] for item in text))
        if classification:
            summary_parts.append("Class: " + str(classification["value"] or "uncertain"))
        if events:
            summary_parts.append("Events: " + "; ".join(events))
        if objects:
            summary_parts.append("Objects: " + ", ".join(" ".join([*obj["attributes"].values(), obj["name"]]) for obj in objects if obj["name"]))
        if relations:
            names = {obj["id"]: obj["name"] for obj in objects}
            summary_parts.append("; ".join(f"{names[r['subject']]} {r['predicate']} {names[r['object']]}" for r in relations))
        extra = {}
        if fields:
            for key in ("headline", "people"):
                choice = form.get(key)
                value = choice.get("value") if isinstance(choice, dict) else None
                if key == "people":
                    extra[key] = str(value) if type(value) is int and 0 <= value <= 32 else None
                else:
                    extra[key] = _text(value, 256) or None
                if extra[key] is not None:
                    summary_parts.append(f"{key}: {extra[key]}")
        return {**({"ocr_skipped": True} if skip_ocr else {}),
                **({"fields": extra} if fields else {}), "scene": scene, "objects": objects, "text": text, "relations": relations,
                "events": events, "classification": classification,
                "summary": _text(". ".join(part for part in summary_parts if part), 4000)}

    def embed(self, text: str) -> bytes:
        if not isinstance(text, str) or not text.strip() or len(text) > MAX_TEXT_LENGTH:
            raise ValueError(f"text must be nonempty and at most {MAX_TEXT_LENGTH} characters")
        if self._needle is None:
            from cactus import Needle
            self._needle = Needle(weights=self.model_dir / "needle3.cact", stateless=True)
        try:
            vector = self._needle.embed(text)
        except Exception:
            # A dead embedding subprocess must not poison subsequent requests.
            failed, self._needle = self._needle, None
            failed.close()
            raise
        if len(vector) != EMBEDDING_DIMENSION:
            raise RuntimeError(f"expected 3072 embedding dimensions, got {len(vector)}")
        norm = math.sqrt(sum(float(value) ** 2 for value in vector))
        if not math.isfinite(norm) or norm == 0:
            raise RuntimeError("model returned invalid embedding")
        normalized = [float(value) / norm for value in vector]
        if any(not math.isfinite(value) for value in normalized):
            raise RuntimeError("model returned invalid embedding")
        return struct.pack("<3072f", *normalized)
