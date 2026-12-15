from __future__ import annotations

import io
import math
from pathlib import Path
import struct
import sys

import pytest
from PIL import Image

HERE = Path(__file__).resolve().parent
MODEL_DIR = Path(__import__("os").environ.get("VISION_MODEL_DIR", Path.home() / ".cache/conspect/vision"))
FEED = Path(__import__("os").environ.get("VISION_TEST_IMAGE", ""))
sys.path.insert(0, str(HERE.parents[1]))

from tools.vision.models import Models, MAX_JPEG_BYTES, MAX_IMAGE_PIXELS  # noqa: E402


def _jpeg() -> bytes:
    output = io.BytesIO()
    Image.new("RGB", (48, 32), "green").save(output, "JPEG")
    return output.getvalue()


def _models() -> Models:
    return Models(MODEL_DIR)


def test_rejects_bad_or_oversized_jpeg_and_labels() -> None:
    model = object.__new__(Models)
    for image in (b"", b"not jpeg", b"x" * (MAX_JPEG_BYTES + 1), bytearray(b"x")):
        with pytest.raises(ValueError):
            model.describe(image, [])
    with pytest.raises(ValueError):
        model.describe(_jpeg(), [" "])
    with pytest.raises(ValueError):
        model.describe(_jpeg(), ["label"] * 65)


def test_real_inference_contract_and_embedding_bytes() -> None:
    model = _models()
    with Image.open(FEED) as source:
        image = source.convert("RGB")
    data = io.BytesIO()
    image.save(data, format="JPEG")
    result = model.describe(data.getvalue(), ["sports video game", "outdoor scene"])
    assert set(result) == {"scene", "objects", "text", "relations", "events", "classification", "summary"}
    assert all(isinstance(value, str) for value in result["scene"].values())
    assert all(0 <= coordinate <= 1000 for obj in result["objects"] for coordinate in obj["bbox"])
    assert all(len(entry["bbox"]) == 4 for entry in result["text"])
    assert result["classification"] is not None
    assert set(result["classification"]["probabilities"]) == {"sports video game", "outdoor scene"}
    assert result["summary"] and any(x["string"] for x in result["text"])
    embedded = model.embed(result["summary"])
    assert len(embedded) == 3072 * 4
    values = struct.unpack("<3072f", embedded)
    assert all(math.isfinite(value) for value in values)
    assert sum(value * value for value in values) == pytest.approx(1, abs=0.001)


def test_embedding_semantic_ranking() -> None:
    model = _models()
    query = struct.unpack("<3072f", model.embed("a red apple on a table"))
    relevant = struct.unpack("<3072f", model.embed("a ripe red apple resting on a wooden table"))
    unrelated = struct.unpack("<3072f", model.embed("a passenger train crossing a snowy mountain"))
    cosine = lambda a, b: sum(x * y for x, y in zip(a, b))
    assert cosine(query, relevant) > cosine(query, unrelated)


def test_offline_fetch_guards_and_version() -> None:
    model = _models()
    assert isinstance(model.VERSION, str) and model.VERSION
    import cactus.agent.fetch as fetch
    with pytest.raises(RuntimeError, match="offline"):
        fetch.fetch_weights("mirage")


def test_oversized_image_rejected_before_inference(monkeypatch: pytest.MonkeyPatch) -> None:
    model = object.__new__(Models)
    model._mirage = None
    monkeypatch.setattr("tools.vision.models.MAX_IMAGE_PIXELS", 10)
    oversized = io.BytesIO()
    Image.new("RGB", (4, 4)).save(oversized, "JPEG")
    with pytest.raises(ValueError, match="pixel limit"):
        model.describe(oversized.getvalue(), [])


def test_prepares_rgb_bytes_once_for_both_wrapper_calls() -> None:
    class MirageStub:
        def __init__(self) -> None:
            self.describe_call = None
            self.extract_call = None

        def describe(self, image: bytes, **kwargs: object) -> list[str]:
            self.describe_call = (image, kwargs)
            return []

        def extract(self, image: bytes, schema: dict[str, object], **kwargs: object) -> dict[str, object]:
            self.extract_call = (image, schema, kwargs)
            return {"form": {}}

    model = object.__new__(Models)
    stub = MirageStub()
    model._mirage = stub
    result = model.describe(_jpeg(), ["label"], fields=True)

    assert stub.describe_call is not None and stub.extract_call is not None
    packed, describe_args = stub.describe_call
    extract_packed, _schema, extract_args = stub.extract_call
    assert packed is extract_packed
    assert isinstance(packed, bytes) and len(packed) == 48 * 32 * 3
    assert (describe_args["width"], describe_args["height"]) == (48, 32)
    assert (extract_args["width"], extract_args["height"]) == (48, 32)
    assert result["classification"] == {"value": None, "probabilities": {"label": 0.0}}


def test_non_dict_mirage_results_are_handled() -> None:
    class MirageStub:
        def describe(self, image: bytes, **kwargs: object) -> list[str]:
            return []

        def extract(self, image: bytes, schema: dict[str, object], **kwargs: object) -> list[str]:
            return []

    model = object.__new__(Models)
    model._mirage = MirageStub()
    result = model.describe(_jpeg(), ["label"])
    assert result["classification"] == {"value": None, "probabilities": {"label": 0.0}}
    assert result["objects"] == [] and result["text"] == []


def test_invalid_text_rejected() -> None:
    model = object.__new__(Models)
    for text in ("", " " , "x" * 32769, None):
        with pytest.raises(ValueError):
            model.embed(text)


def test_no_native_models_resident_until_needed(monkeypatch: pytest.MonkeyPatch) -> None:
    from unittest.mock import Mock
    import cactus
    vision = Mock()
    vision.return_value.describe.return_value = {'scene': {'setting': 'studio'}}
    text = Mock()
    text.return_value.embed.return_value = [1.0] + [0.0] * 3071
    monkeypatch.setattr(cactus, 'Mirage', vision)
    monkeypatch.setattr(cactus, 'Needle', text)
    model = _models()
    vision.assert_not_called()
    text.assert_not_called()
    for _ in range(2):
        model.describe(_jpeg(), [])
    vision.assert_called_once()
    text.assert_not_called()
    for _ in range(2):
        model.embed('sports')
    text.assert_called_once()


def test_embedding_process_failure_releases_dead_instance(monkeypatch: pytest.MonkeyPatch) -> None:
    from unittest.mock import Mock
    import cactus
    dead, healthy = Mock(), Mock()
    dead.embed.side_effect = RuntimeError('worker stopped')
    healthy.embed.return_value = [1.0] + [0.0] * 3071
    monkeypatch.setattr(cactus, 'Needle', Mock(side_effect=[dead, healthy]))
    model = _models()
    with pytest.raises(RuntimeError, match='worker stopped'):
        model.embed('first')
    dead.close.assert_called_once()
    assert len(model.embed('second')) == 12288


def test_manual_no_ocr_omits_native_section_and_marks_metadata() -> None:
    from unittest.mock import Mock
    model = object.__new__(Models)
    model._mirage = Mock()
    model._mirage.describe.return_value = {'scene': {'setting': 'studio'}}
    quick = model.describe(_jpeg(), [], skip_ocr=True)
    assert 'text' not in model._mirage.describe.call_args.kwargs['sections']
    assert quick['ocr_skipped'] and quick['text'] == []
    full = model.describe(_jpeg(), [])
    assert 'text' in model._mirage.describe.call_args.kwargs['sections']
    assert 'ocr_skipped' not in full
