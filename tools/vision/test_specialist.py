"""Offline CPU smoke tests for specialist detectors."""
from pathlib import Path

import numpy as np
import pytest

if __package__:
    from .provision_specialist import MODEL_NAME, provision
    from .specialist import Specialists
else:
    from provision_specialist import MODEL_NAME, provision
    from specialist import Specialists

FIXTURE_SHA256 = "7de7ed51a1594fff247f4cae2301eceacf5313d6011e37b4a4c8733f7bb72c07"


def _model_source() -> Path:
    """An operator-provisioned model keeps committed code/test assets small."""
    import os

    candidate = Path(os.environ.get("VISION_YUNET_MODEL", Path(__file__).parent / MODEL_NAME))
    if not candidate.is_file():
        pytest.skip("provide the pinned YuNet artifact through VISION_YUNET_MODEL")
    return candidate


def test_provisioner_rejects_tampered_model(tmp_path: Path):
    source = tmp_path / "bad.onnx"
    source.write_bytes(b"not a model")
    with pytest.raises(ValueError, match="SHA-256"):
        provision(source, tmp_path / "models")


def test_cpu_yunet_fixture_and_normalized_boxes(tmp_path: Path):
    import hashlib
    import os

    model_dir = provision(_model_source(), tmp_path / "models")
    assert (model_dir / "face_detection_yunet_2023mar.onnx").is_file()
    fixture = Path(os.environ.get("VISION_TEST_IMAGE", Path(__file__).parent / "fixture_lena.jpg"))
    if not fixture.is_file():
        pytest.skip("provide the pinned Lena CPU fixture through VISION_TEST_IMAGE")
    assert hashlib.sha256(fixture.read_bytes()).hexdigest() == FIXTURE_SHA256
    import cv2

    bgr = cv2.imread(str(fixture))
    assert bgr is not None
    rgb = cv2.cvtColor(bgr, cv2.COLOR_BGR2RGB)
    detector = Specialists(model_dir, device=None)
    assert detector.provider == "CPUExecutionProvider"
    assert detector.model == "YuNet"
    results = detector.faces(rgb)
    assert results, "pinned Lena face fixture should produce a detection"
    assert len(results) == 1
    x1, y1, x2, y2 = results[0]["box"]
    assert 0.40 < x1 < 0.47 and 0.35 < y1 < 0.43
    assert 0.68 < x2 < 0.75 and 0.75 < y2 < 0.83
    for item in results:
        assert item["label"] == "face"
        assert 0 <= item["score"] <= 1
        x1, y1, x2, y2 = item["box"]
        assert 0 <= x1 < x2 <= 1 and 0 <= y1 < y2 <= 1
    assert detector.logos(rgb) == []


def test_person_contours_are_bounded_and_normalized():
    mask = np.zeros((192, 192), dtype=np.uint8)
    mask[48:144, 48:144] = 1
    polygons = Specialists.contours(mask)
    assert len(polygons) == 1
    assert len(polygons[0]) == 8
    assert min(polygons[0]) == .25
    assert .74 < max(polygons[0]) <= .75


def test_logo_reference_match_with_perspective_and_input_validation(tmp_path: Path):
    import cv2

    model_dir = provision(_model_source(), tmp_path / "models")
    rng = np.random.default_rng(21)
    reference = np.zeros((180, 240, 3), np.uint8)
    for i in range(240):
        x, y = int(rng.integers(8, 232)), int(rng.integers(8, 172))
        color = tuple(int(v) for v in rng.integers(40, 256, size=3))
        cv2.circle(reference, (x, y), int(rng.integers(2, 8)), color, -1)
    cv2.rectangle(reference, (3, 3), (236, 176), (0, 200, 255), 3)
    cv2.putText(reference, "BRAND 42", (25, 95), cv2.FONT_HERSHEY_COMPLEX, 1.1, (255, 0, 50), 3)
    (model_dir / "logos").mkdir(parents=True, exist_ok=True)
    cv2.imwrite(str(model_dir / "logos" / "sample.png"), reference)
    detector = Specialists(model_dir, device=None)
    scene = np.zeros((400, 600, 3), np.uint8)
    src = np.float32([[0, 0], [239, 0], [239, 179], [0, 179]])
    dst = np.float32([[170, 95], [420, 110], [400, 310], [155, 285]])
    homography = cv2.getPerspectiveTransform(src, dst)
    warped = cv2.warpPerspective(reference, homography, (600, 400))
    mask = cv2.warpPerspective(np.full(reference.shape[:2], 255, np.uint8), homography, (600, 400))
    scene[mask > 0] = warped[mask > 0]
    hits = detector.logos(scene)
    assert hits and hits[0]["label"] == "sample"
    x1, y1, x2, y2 = hits[0]["box"]
    assert .2 < x1 < .35 and .15 < y1 < .35 and .62 < x2 < .75 and .65 < y2 < .85
    with pytest.raises(ValueError):
        detector.faces(np.zeros((8, 8), np.uint8))


def test_logo_matching_uses_ransac_to_reject_unrelated_background(tmp_path: Path):
    import cv2

    model_dir = provision(_model_source(), tmp_path / "models")
    (model_dir / "logos").mkdir()
    reference = np.zeros((140, 200, 3), np.uint8)
    rng = np.random.default_rng(7)
    for _ in range(150):
        x, y = int(rng.integers(4, 196)), int(rng.integers(4, 136))
        cv2.circle(reference, (x, y), int(rng.integers(2, 7)), tuple(int(v) for v in rng.integers(40, 256, 3)), -1)
    cv2.imwrite(str(model_dir / "logos" / "target.png"), reference)
    detector = Specialists(model_dir, None)
    unrelated = np.random.default_rng(88).integers(0, 256, (360, 520, 3), dtype=np.uint8)
    assert detector.logos(unrelated) == []
