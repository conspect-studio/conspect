"""Dependency-free CPU correctness fixture and contract tests for fast_ocr."""
import unittest
from pathlib import Path
import tempfile
import os

try:
    import numpy as np
except ImportError:
    np = None


class TestFastOcr(unittest.TestCase):
    def test_boxes_clipped_and_normalized(self):
        from tools.vision.fast_ocr import normalize_box
        self.assertEqual(normalize_box([-2, 5, 50, 40], 100, 50), [0.0, 0.1, 0.5, 0.8])
        self.assertEqual(normalize_box([10, 20, 5, 4], 100, 100), [0.05, 0.04, 0.1, 0.2])

    def test_uses_real_cpu_sessions_and_recognizes_cpu_fixture(self):
        """Opt-in golden fixture: provision real PP-OCRv5 artifacts first."""
        if np is None:
            self.skipTest("numpy is not installed")
        from tools.vision.fast_ocr import Reader
        model_dir = os.environ.get("VISION_OCR_MODEL_DIR")
        if not model_dir:
            default = Path(__file__).parent / ".scratch" / "ocr-models"
            if not default.is_dir():
                self.skipTest("set VISION_OCR_MODEL_DIR after provisioning models")
            model_dir = str(default)
        reader = Reader(Path(model_dir), device=None)
        import cv2
        frame = np.full((720, 1280, 3), (40, 90, 30), np.uint8)
        cv2.rectangle(frame, (0, 560), (1279, 680), (40, 40, 180), -1)
        cv2.putText(frame, "BREAKING NEWS 0001", (70, 645), cv2.FONT_HERSHEY_SIMPLEX,
                    2.1, (255, 255, 255), 4, cv2.LINE_AA)
        resized = cv2.resize(frame, (640, 360), interpolation=cv2.INTER_AREA)
        results = reader.read(resized)
        self.assertEqual(reader.provider, "CPUExecutionProvider")
        self.assertTrue(results)
        self.assertIn("BREAKING NEWS", " ".join(item["text"] for item in results).upper())
        self.assertTrue(all(0 <= item["score"] <= 1 for item in results))
        self.assertTrue(all(0 <= v <= 1 for item in results for v in item["box"]))

    def test_invalid_rgb_rejected_before_runtime(self):
        if np is None:
            self.skipTest("numpy is not installed")
        from tools.vision.fast_ocr import Reader
        with tempfile.TemporaryDirectory() as tmp:
            reader = Reader.__new__(Reader)
            reader.model_dir = Path(tmp)
            with self.assertRaises(ValueError):
                reader.read(np.zeros((5, 5, 4), dtype=np.uint8))


if __name__ == "__main__":
    unittest.main()
