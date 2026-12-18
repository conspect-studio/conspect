#!/usr/bin/env python3
"""Bounded-memory PP-OCRv5 English text detection and recognition using ONNX Runtime."""
from __future__ import annotations

from pathlib import Path
import argparse
import hashlib
import json
import time

import cv2
import numpy as np
import onnxruntime as ort

MODEL = "PP-OCRv5"
THREADS = 2
MAX_SIDE = 640
MAX_PIXELS = 4096 * 2160
MODEL_HASHES = {
    "det.onnx": "61824840edf6e74581898930b8091b1b2318f4b2705a2e8a40ad3de7ac480133",
    "rec.onnx": "4e16deb22c4da6468bdca539b2cd3c8687825538b67109177c47d359ab994cd7",
    "dict.txt": "e025a66d31f327ba0c232e03f407ae8d105e1e709e7ccb3f408aa778c24e70d6",
}


def normalize_box(box, width: int, height: int) -> list[float]:
    if width <= 0 or height <= 0:
        raise ValueError("image dimensions must be positive")
    x1, y1, x2, y2 = map(float, box)
    x1, x2 = sorted((min(max(x1, 0.0), width), min(max(x2, 0.0), width)))
    y1, y2 = sorted((min(max(y1, 0.0), height), min(max(y2, 0.0), height)))
    return [x1 / width, y1 / height, x2 / width, y2 / height]


def _session_options():
    options = ort.SessionOptions()
    options.intra_op_num_threads = THREADS
    options.inter_op_num_threads = 1
    options.execution_mode = ort.ExecutionMode.ORT_SEQUENTIAL
    options.graph_optimization_level = ort.GraphOptimizationLevel.ORT_ENABLE_ALL
    # Keep ORT's CPU arena from retaining unbounded allocations across frames.
    options.enable_cpu_mem_arena = False
    return options


class Reader:
    """PP-OCRv5 reader. device=None explicitly selects CPU; integer selects CUDA device."""

    def __init__(self, model_dir: Path, device: int | None):
        self.model_dir = Path(model_dir)
        self.model = MODEL
        self.provider = "CPUExecutionProvider"
        options = _session_options()
        if device is None:
            providers = ["CPUExecutionProvider"]
        else:
            available = ort.get_available_providers()
            if "CUDAExecutionProvider" not in available:
                raise RuntimeError("CUDAExecutionProvider unavailable; refusing CPU fallback")
            providers = [("CUDAExecutionProvider", {"device_id": int(device), "gpu_mem_limit": 768 * 1024 * 1024,
                                                     "arena_extend_strategy": "kSameAsRequested",
                                                     "cudnn_conv_algo_search": "HEURISTIC"})]
            self.provider = "CUDAExecutionProvider"
        det = self.model_dir / "det.onnx"
        rec = self.model_dir / "rec.onnx"
        dictionary = self.model_dir / "dict.txt"
        for path in (det, rec, dictionary):
            if not path.is_file():
                raise FileNotFoundError(f"OCR artifact missing: {path}")
            if hashlib.sha256(path.read_bytes()).hexdigest() != MODEL_HASHES[path.name]:
                raise ValueError(f"OCR artifact checksum mismatch: {path.name}")
        self.detector = ort.InferenceSession(str(det), sess_options=options, providers=providers)
        self.recognizer = ort.InferenceSession(str(rec), sess_options=options, providers=providers)
        for session in (self.detector, self.recognizer):
            active = session.get_providers()
            # ORT also registers CPU for host shape operations on CUDA sessions.
            if not active or active[0] != self.provider:
                raise RuntimeError(f"requested provider did not activate: {active}")
            session.disable_fallback()
        # PP-OCR appends the space class after the dictionary.
        self.keys = ["blank"] + dictionary.read_text(encoding="utf-8").splitlines() + [" "]
        self._det_input = self.detector.get_inputs()[0].name
        self._rec_input = self.recognizer.get_inputs()[0].name

    def read(self, rgb: np.ndarray) -> list[dict]:
        if not isinstance(rgb, np.ndarray) or rgb.dtype != np.uint8 or rgb.ndim != 3 or rgb.shape[2] != 3:
            raise ValueError("rgb must be an HWC RGB uint8 numpy array")
        height, width = rgb.shape[:2]
        if height < 1 or width < 1 or height * width > MAX_PIXELS:
            raise ValueError(f"image must be non-empty and at most {MAX_PIXELS} pixels")
        scale = min(1.0, MAX_SIDE / max(height, width), (MAX_PIXELS / (height * width)) ** 0.5)
        if scale < 1:
            image = cv2.resize(rgb, (max(1, round(width * scale)), max(1, round(height * scale))), interpolation=cv2.INTER_AREA)
        else:
            image = rgb
        ih, iw = image.shape[:2]
        # DB detector expects three-channel, normalized input, dimensions divisible by 32.
        dh, dw = ((ih + 31) // 32) * 32, ((iw + 31) // 32) * 32
        canvas = np.zeros((dh, dw, 3), np.float32)
        canvas[:ih, :iw] = (image.astype(np.float32) / 255.0 - 0.5) / 0.5
        tensor = np.transpose(canvas, (2, 0, 1))[None]
        maps = self.detector.run(None, {self._det_input: tensor})[0]
        if maps.ndim == 4:
            probability = maps[0, 0]
        elif maps.ndim == 3:
            probability = maps[0]
        else:
            raise RuntimeError(f"unexpected detector output shape: {maps.shape}")
        bitmap = (probability > 0.3).astype(np.uint8)
        # DB maps contain character-scale islands. Close nearby glyphs into text lines,
        # while preserving separate lines, then crop component bounds from original map.
        kernel_w = max(3, min(17, round(probability.shape[1] * 0.012)))
        joined = cv2.dilate(bitmap, cv2.getStructuringElement(cv2.MORPH_RECT, (kernel_w, 3)))
        contours, _ = cv2.findContours(joined, cv2.RETR_EXTERNAL, cv2.CHAIN_APPROX_SIMPLE)
        boxes = []
        for contour in contours:
            x, y, bw, bh = cv2.boundingRect(contour)
            if bw < 3 or bh < 3:
                continue
            region = bitmap[y:y + bh, x:x + bw]
            ys, xs = np.where(region)
            if not len(xs):
                continue
            x0, y0 = x + int(xs.min()), y + int(ys.min())
            x1, y1 = x + int(xs.max()) + 1, y + int(ys.max()) + 1
            # Detector map may be stride-4 relative to padded input. Crop to actual
            # image extent before mapping: padding area is not part of the frame.
            boxes.append((min(iw, x0 * dw / probability.shape[1]), min(ih, y0 * dh / probability.shape[0]),
                          min(iw, x1 * dw / probability.shape[1]), min(ih, y1 * dh / probability.shape[0])))
        boxes.sort(key=lambda b: (b[1], b[0]))
        results = []
        for box in boxes[:32]:
            x1, y1, x2, y2 = box
            pad_x, pad_y = (x2 - x1) * 0.12, (y2 - y1) * 0.45
            x1, y1 = max(0, int(x1 - pad_x)), max(0, int(y1 - pad_y))
            x2, y2 = min(iw, int(x2 + pad_x)), min(ih, int(y2 + pad_y))
            crop = image[y1:y2, x1:x2]
            if crop.size == 0:
                continue
            text, score = self._recognize(crop)
            if text:
                results.append({"text": text, "score": float(score),
                                "box": normalize_box([x1 / scale, y1 / scale, x2 / scale, y2 / scale], width, height)})
        return results

    def _recognize(self, crop: np.ndarray) -> tuple[str, float]:
        h, w = crop.shape[:2]
        input_shape = self.recognizer.get_inputs()[0].shape
        target_h = int(input_shape[2]) if isinstance(input_shape[2], int) else 48
        target_w = min(320, max(32, round(w * target_h / h)))
        resized = cv2.resize(crop, (target_w, target_h), interpolation=cv2.INTER_LINEAR)
        tensor = (resized.astype(np.float32) / 255.0 - 0.5) / 0.5
        tensor = np.transpose(tensor, (2, 0, 1))[None]
        output = self.recognizer.run(None, {self._rec_input: tensor})[0]
        logits = output[0]
        indices = np.argmax(logits, axis=-1)
        # Paddle OCR export emits normalized class probabilities; avoid a second softmax.
        if np.all(logits >= 0) and np.allclose(logits.sum(axis=-1), 1.0, atol=1e-3):
            probs = logits
        else:
            shifted = logits - logits.max(axis=-1, keepdims=True)
            probs = np.exp(shifted)
            probs /= probs.sum(axis=-1, keepdims=True)
        chars, scores, previous = [], [], -1
        for i, index in enumerate(indices):
            index = int(index)
            if index != 0 and index != previous and index < len(self.keys):
                chars.append(self.keys[index])
                scores.append(float(probs[i, index]))
            previous = index
        return "".join(chars), float(sum(scores) / len(scores)) if scores else 0.0


def _benchmark() -> int:
    parser = argparse.ArgumentParser(description="Reproducible PP-OCR CPU/GPU inference benchmark")
    parser.add_argument("model_dir", type=Path)
    parser.add_argument("image", type=Path, help="RGB image fixture")
    parser.add_argument("--device", type=int, help="CUDA device index; omitted means explicit CPU")
    parser.add_argument("--warmup", type=int, default=2)
    parser.add_argument("--runs", type=int, default=10)
    args = parser.parse_args()
    if args.warmup < 0 or args.runs < 1:
        parser.error("--warmup must be >= 0 and --runs >= 1")
    from PIL import Image
    reader = Reader(args.model_dir, device=args.device)
    image = np.asarray(Image.open(args.image).convert("RGB"))
    for _ in range(args.warmup):
        reader.read(image)
    samples = []
    for _ in range(args.runs):
        start = time.perf_counter()
        reader.read(image)
        samples.append(time.perf_counter() - start)
    samples.sort()
    print(json.dumps({"model": reader.model, "provider": reader.provider,
                      "image": [int(image.shape[1]), int(image.shape[0])],
                      "warmup": args.warmup, "runs": args.runs,
                      "median_seconds": samples[len(samples) // 2],
                      "p95_seconds": samples[min(len(samples) - 1, int(len(samples) * .95))]}, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(_benchmark())
