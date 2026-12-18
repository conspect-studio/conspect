"""Offline YOLOX-Tiny object detection using ONNX Runtime."""
from __future__ import annotations

import argparse
import hashlib
from pathlib import Path
import time
from typing import Any

import cv2
import numpy as np
import onnxruntime as ort

INPUT_SIZE = 416
MODEL_FILENAME = "yolox_tiny.onnx"
MODEL_SHA256 = "427cc366d34e27ff7a03e2899b5e3671425c262ea2291f88bb942bc1cc70b0f7"
MODEL_REVISION = "26fe469d123768f9644f692b7870915d74994bdc"
MODEL_URL = f"https://huggingface.co/inference4j/yolox-tiny/resolve/{MODEL_REVISION}/model.onnx"
MODEL_LICENSE = "Apache-2.0"
MODEL_PROVENANCE = (
    "YOLOX-Tiny official ONNX export from Megvii YOLOX 0.1.1rc0; "
    "weights trained on COCO 2017 train from scratch; Apache-2.0. "
    "Pinned mirror: https://huggingface.co/inference4j/yolox-tiny/tree/" + MODEL_REVISION
)

COCO_LABELS = (
    "person", "bicycle", "car", "motorcycle", "airplane", "bus", "train", "truck", "boat",
    "traffic light", "fire hydrant", "stop sign", "parking meter", "bench", "bird", "cat",
    "dog", "horse", "sheep", "cow", "elephant", "bear", "zebra", "giraffe", "backpack",
    "umbrella", "handbag", "tie", "suitcase", "frisbee", "skis", "snowboard", "sports ball",
    "kite", "baseball bat", "baseball glove", "skateboard", "surfboard", "tennis racket",
    "bottle", "wine glass", "cup", "fork", "knife", "spoon", "bowl", "banana", "apple",
    "sandwich", "orange", "broccoli", "carrot", "hot dog", "pizza", "donut", "cake", "chair",
    "couch", "potted plant", "bed", "dining table", "toilet", "tv", "laptop", "mouse",
    "remote", "keyboard", "cell phone", "microwave", "oven", "toaster", "sink", "refrigerator",
    "book", "clock", "vase", "scissors", "teddy bear", "hair drier", "toothbrush",
)


def _letterbox(rgb: np.ndarray) -> tuple[np.ndarray, float, tuple[int, int]]:
    """Convert HWC RGB uint8 to YOLOX's padded NCHW BGR float input."""
    if not isinstance(rgb, np.ndarray) or rgb.dtype != np.uint8 or rgb.ndim != 3 or rgb.shape[2] != 3:
        raise ValueError("rgb must be an HWC RGB uint8 numpy array")
    h, w = rgb.shape[:2]
    if not h or not w:
        raise ValueError("rgb dimensions must be nonzero")
    scale = min(INPUT_SIZE / h, INPUT_SIZE / w)
    nw, nh = max(1, int(w * scale)), max(1, int(h * scale))
    resized = cv2.resize(rgb, (nw, nh), interpolation=cv2.INTER_LINEAR)
    canvas = np.full((INPUT_SIZE, INPUT_SIZE, 3), 114, dtype=np.uint8)
    canvas[:nh, :nw] = resized
    bgr = canvas[:, :, ::-1].copy()
    return np.ascontiguousarray(bgr.transpose(2, 0, 1)[None], dtype=np.float32), scale, (nw, nh)


def _decode(output: np.ndarray, width: int, height: int, scale: float,
            original_width: int, original_height: int, score_threshold: float,
            nms_threshold: float) -> list[dict[str, Any]]:
    """Decode raw YOLOX output, apply class-agnostic NMS and normalize boxes."""
    rows = np.asarray(output)
    if rows.ndim == 3 and rows.shape[0] == 1:
        rows = rows[0]
    if rows.shape != (3549, 85):
        raise ValueError(f"unexpected YOLOX output shape {np.asarray(output).shape}")
    strides = (8, 16, 32)
    grids: list[tuple[int, int]] = []
    for stride in strides:
        side = INPUT_SIZE // stride
        grids.extend((x, y) for y in range(side) for x in range(side))
    grid = np.asarray(grids, dtype=np.float32)
    stride_vec = np.repeat(np.asarray(strides, dtype=np.float32), [52 * 52, 26 * 26, 13 * 13])
    # Protect exp from malformed model output while keeping valid logits unchanged.
    center = (rows[:, :2] + grid) * stride_vec[:, None]
    wh = np.exp(np.clip(rows[:, 2:4], -20, 20)) * stride_vec[:, None]
    boxes = np.concatenate((center - wh / 2, center + wh / 2), axis=1) / scale
    class_scores = rows[:, 5:] * rows[:, 4:5]
    classes = class_scores.argmax(axis=1)
    scores = class_scores[np.arange(len(rows)), classes]
    valid = np.isfinite(scores) & np.isfinite(boxes).all(axis=1) & (scores >= score_threshold)
    indices = np.flatnonzero(valid)
    if not len(indices):
        return []
    xywh = [[float(boxes[i, 0]), float(boxes[i, 1]),
             float(boxes[i, 2] - boxes[i, 0]), float(boxes[i, 3] - boxes[i, 1])] for i in indices]
    # NMS across classes, matching the published YOLOX demo.
    ordered = sorted(range(len(indices)), key=lambda j: float(scores[indices[j]]), reverse=True)
    agnostic: list[int] = []
    for candidate in ordered:
        bx = boxes[indices[candidate]]
        area = max(0.0, bx[2] - bx[0]) * max(0.0, bx[3] - bx[1])
        duplicate = False
        for kept in agnostic:
            by = boxes[indices[kept]]
            intersection = (max(0.0, min(bx[2], by[2]) - max(bx[0], by[0])) *
                            max(0.0, min(bx[3], by[3]) - max(bx[1], by[1])))
            union = area + max(0.0, by[2] - by[0]) * max(0.0, by[3] - by[1]) - intersection
            if union > 0 and intersection / union > nms_threshold:
                duplicate = True
                break
        if not duplicate:
            agnostic.append(candidate)
    if not agnostic:
        return []
    detections = []
    for local in agnostic:
        i = indices[local]
        x1, y1, x2, y2 = boxes[i]
        # Clip to image and enforce ordered xyxy coordinates.
        x1, x2 = sorted((min(max(float(x1), 0.0), original_width), min(max(float(x2), 0.0), original_width)))
        y1, y2 = sorted((min(max(float(y1), 0.0), original_height), min(max(float(y2), 0.0), original_height)))
        detections.append({"label": COCO_LABELS[int(classes[i])], "score": float(scores[i]),
                           "box": [x1 / original_width, y1 / original_height,
                                   x2 / original_width, y2 / original_height]})
    return detections


class Detector:
    """Load a provisioned local YOLOX-Tiny ONNX model and run detection."""

    def __init__(self, model_dir: Path, device: int | None = None):
        if device is not None:
            if not isinstance(device, int) or device < 0:
                raise ValueError("device must be None or a non-negative CUDA device index")
            if "CUDAExecutionProvider" not in ort.get_available_providers():
                raise RuntimeError("CUDAExecutionProvider requested but unavailable")
        model = Path(model_dir) / MODEL_FILENAME
        if not model.is_file():
            raise FileNotFoundError(f"missing {model}; run tools/vision/provision_detect.py")
        with model.open('rb') as stream:
            if hashlib.file_digest(stream, 'sha256').hexdigest() != MODEL_SHA256:
                raise ValueError('Unexpected YOLOX weights')
        options = ort.SessionOptions()
        options.intra_op_num_threads = 1
        options.inter_op_num_threads = 1
        options.execution_mode = ort.ExecutionMode.ORT_SEQUENTIAL
        options.enable_mem_pattern = True
        options.enable_cpu_mem_arena = True
        if device is None:
            providers = ["CPUExecutionProvider"]
        else:
            # ORT GPU packages may need bundled CUDA DLLs on Windows; preload is safe when present.
            preload = getattr(ort, "preload_dlls", None)
            if preload:
                preload()
            providers = [("CUDAExecutionProvider", {"device_id": device, "gpu_mem_limit": 512 * 1024**2,
                                                     "cudnn_conv_algo_search": "HEURISTIC"}), "CPUExecutionProvider"]
        self._session = ort.InferenceSession(str(model), sess_options=options, providers=providers)
        active = self._session.get_providers()
        if device is not None and (not active or active[0] != "CUDAExecutionProvider"):
            raise RuntimeError("CUDAExecutionProvider requested but session did not activate CUDA")
        if device is None and (not active or active[0] != "CPUExecutionProvider"):
            raise RuntimeError("CPUExecutionProvider requested but session did not activate CPU")
        self._session.disable_fallback()
        self.provider = active[0]
        self.model = f"YOLOX-Tiny ONNX ({MODEL_REVISION})"
        self._input_name = self._session.get_inputs()[0].name
        self._output_name = self._session.get_outputs()[0].name
        self._threshold = 0.25
        self._nms = 0.45

    def detect(self, rgb: np.ndarray) -> list[dict[str, Any]]:
        """Detect objects in an HWC RGB uint8 image; return normalized xyxy boxes."""
        tensor, scale, _ = _letterbox(rgb)
        output = self._session.run([self._output_name], {self._input_name: tensor})[0]
        height, width = rgb.shape[:2]
        return _decode(output, width, height, scale, width, height, self._threshold, self._nms)


def benchmark(model_dir: Path, image_path: Path, device: int | None = None, repeats: int = 3) -> dict[str, Any]:
    """Run repeatable local image benchmark and report model/provider and timings."""
    image = cv2.imread(str(image_path), cv2.IMREAD_COLOR)
    if image is None:
        raise ValueError(f"cannot read image: {image_path}")
    rgb = cv2.cvtColor(image, cv2.COLOR_BGR2RGB)
    detector = Detector(model_dir, device=device)
    start = time.perf_counter()
    results = [detector.detect(rgb) for _ in range(repeats)]
    elapsed = time.perf_counter() - start
    return {"model": detector.model, "provider": detector.provider, "repeats": repeats,
            "seconds": elapsed, "seconds_per_image": elapsed / repeats,
            "detections": results[-1]}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("model_dir", type=Path)
    parser.add_argument("image", type=Path, help="local image used for reproducible benchmark")
    parser.add_argument("--device", type=int, help="CUDA device index; omitted selects CPU")
    parser.add_argument("--repeats", type=int, default=3)
    args = parser.parse_args()
    if args.repeats < 1 or args.repeats > 100:
        parser.error("--repeats must be in 1..100")
    import json
    print(json.dumps(benchmark(args.model_dir, args.image, args.device, args.repeats), sort_keys=True))


if __name__ == "__main__":
    main()
