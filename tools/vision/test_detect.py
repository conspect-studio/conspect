"""Tests for offline YOLOX-Tiny detection, with an injected ORT session."""
from __future__ import annotations

import unittest
from pathlib import Path
import tempfile
from unittest.mock import patch

import numpy as np

from tools.vision.detect import Detector, _decode, _letterbox


class FakeSession:
    def __init__(self, output, providers=("CPUExecutionProvider",)):
        self.output = output
        self.providers = providers

    def get_inputs(self):
        return [type("Input", (), {"name": "images", "shape": [1, 3, 416, 416]})()]

    def get_outputs(self):
        return [type("Output", (), {"name": "output"})()]

    def get_providers(self):
        return list(self.providers)

    def run(self, names, inputs):
        self.inputs = inputs
        return [self.output]


class DetectorTest(unittest.TestCase):
    def test_real_model_cpu_correctness_fixture(self):
        """Run the pinned model on a known object fixture in ignored scratch."""
        import os
        model_dir = Path(os.environ.get("VISION_DETECT_MODEL_DIR", "tools/vision/.model-test"))
        if not (model_dir / "yolox_tiny.onnx").is_file():
            self.skipTest("provision the pinned model to run the real-model fixture")
        image = np.full((416, 416, 3), 114, dtype=np.uint8)
        # This simple high-contrast disc is consistently recognized as a frisbee.
        import cv2
        cv2.circle(image, (208, 208), 100, (255, 255, 255), -1)
        detector = Detector(model_dir, device=None)
        found = detector.detect(image)
        self.assertEqual(detector.provider, "CPUExecutionProvider")
        self.assertTrue(any(item["label"] == "frisbee" and item["score"] >= 0.25 for item in found))
        box = next(item["box"] for item in found if item["label"] == "frisbee")
        self.assertTrue(all(0.0 <= value <= 1.0 for value in box))

    def test_letterbox_rgb_to_bgr_chw_and_inverse_geometry(self):
        image = np.zeros((100, 200, 3), dtype=np.uint8)
        image[0, 0] = [10, 20, 30]  # RGB
        tensor, scale, size = _letterbox(image)
        self.assertEqual(tensor.shape, (1, 3, 416, 416))
        self.assertEqual(tensor.dtype, np.float32)
        self.assertEqual((scale, size), (2.08, (416, 208)))
        # YOLOX expects BGR and bottom/right padding with 114.
        np.testing.assert_array_equal(tensor[0, :, 0, 0], [30, 20, 10])
        np.testing.assert_array_equal(tensor[0, :, 300, 0], [114, 114, 114])

    def test_decode_threshold_nms_and_normalized_boxes(self):
        # One center at grid(0,0), stride 8: decoded box [0,0,8,8].
        rows = np.zeros((1, 3549, 85), dtype=np.float32)
        rows[0, 0, :5] = [0, 0, 0, 0, 0.9]
        rows[0, 0, 5 + 0] = 0.8
        rows[0, 1, :5] = [-1, 0, 0, 0, 0.85]
        rows[0, 1, 5 + 0] = 0.8
        found = _decode(rows, width=416, height=416, scale=1.0, original_width=416,
                        original_height=416, score_threshold=0.25, nms_threshold=0.45)
        self.assertEqual(len(found), 1)
        self.assertEqual(found[0]["label"], "person")
        self.assertAlmostEqual(found[0]["score"], 0.72, places=5)
        self.assertEqual(found[0]["box"], [0.0, 0.0, 4 / 416, 4 / 416])
        self.assertGreater(found[0]["score"], 0.7)

    def test_input_validation_and_cpu_detection(self):
        session = FakeSession(np.zeros((1, 3549, 85), dtype=np.float32))
        detector = Detector.__new__(Detector)
        detector._session = session
        detector._input_name = "images"
        detector._output_name = "output"
        detector._threshold = 0.25
        detector._nms = 0.45
        detector.provider = "CPUExecutionProvider"
        detector.model = "YOLOX-Tiny ONNX"
        result = detector.detect(np.zeros((100, 200, 3), dtype=np.uint8))
        self.assertEqual(result, [])
        self.assertEqual(session.inputs["images"].shape, (1, 3, 416, 416))
        with self.assertRaises(ValueError):
            detector.detect(np.zeros((10, 10, 3), dtype=np.float32))

    def test_decode_rejects_bad_shapes(self):
        with self.assertRaises(ValueError):
            _decode(np.zeros((1, 12, 85)), 416, 416, 1, 416, 416, 0.25, 0.45)

    @patch("tools.vision.detect.MODEL_SHA256", "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
    @patch("tools.vision.detect.ort")
    def test_requested_cuda_fails_closed_if_session_did_not_use_cuda(self, ort):
        ort.get_available_providers.return_value = ["CUDAExecutionProvider", "CPUExecutionProvider"]
        opts = type("Options", (), {})()
        ort.SessionOptions.return_value = opts
        sess = FakeSession(np.zeros((1, 3549, 85), dtype=np.float32))
        ort.InferenceSession.return_value = sess
        with tempfile.TemporaryDirectory() as temp:
            Path(temp, "yolox_tiny.onnx").touch()
            with self.assertRaisesRegex(RuntimeError, "CUDAExecutionProvider"):
                Detector(Path(temp), device=0)
        ort.InferenceSession.assert_called_once()


if __name__ == "__main__":
    unittest.main()
