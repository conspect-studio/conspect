"""Tests for optional ONNX captioning."""
from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import numpy as np

try:
    from .caption import Captioner, ModelError, _manifest
except ImportError:
    from caption import Captioner, ModelError, _manifest


class CaptionTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        for filename in ("vision_encoder.onnx", "embed_tokens.onnx", "decoder_model_merged_q4.onnx",
                        "tokenizer.json", "preprocessor_config.json", "config.json"):
            (self.root / filename).write_bytes(filename.encode())
        (self.root / "caption.json").write_text(json.dumps(_manifest()), encoding="utf-8")

    def tearDown(self):
        self.tmp.cleanup()

    def test_artifact_digest_mismatch_rejected(self):
        (self.root / "caption.json").write_text("{}", encoding="utf-8")
        with self.assertRaises(ModelError):
            Captioner(self.root)

    def test_input_must_be_rgb_uint8_hwc(self):
        cap = object.__new__(Captioner)
        with patch("tools.vision.caption._verify"):
            cap.model_dir = self.root
            cap._Image = None
            with self.assertRaises(ValueError):
                cap.describe(np.zeros((3, 4, 3), dtype=np.float32))

    def test_output_is_trimmed_and_bounded(self):
        cap = object.__new__(Captioner)
        cap._Image = type("Images", (), {"fromarray": staticmethod(lambda rgb, mode: rgb)})
        cap._generate = lambda image, prompt: "  a scene\n"
        self.assertEqual(cap.describe(np.zeros((3, 4, 3), dtype=np.uint8)), "a scene")


if __name__ == "__main__":
    unittest.main()
