"""Offline YuNet face detection and CPU reference-logo localization."""
from __future__ import annotations

import hashlib
from pathlib import Path

import cv2
import numpy as np
import onnxruntime as ort

if __package__:
    from .provision_specialist import MODEL_NAME, MODEL_SHA256
else:
    from provision_specialist import MODEL_NAME, MODEL_SHA256


class Specialists:
    """YuNet face detection and operator-provisioned logo feature matching.

    Logo images belong in ``model_dir/logos``; names identify the labels. Logos
    are detected by ORB descriptor matching plus RANSAC homography inliers,
    yielding a perspective-aware enclosing box (not color/shape guessing).
    """

    def __init__(self, model_dir: Path, device: int | None):
        self.model_dir = Path(model_dir)
        if device not in (None, 0):
            raise ValueError("device must be None for CPU or 0 for CUDA provider")
        model = self.model_dir / MODEL_NAME
        if not model.is_file() or self._sha256(model) != MODEL_SHA256:
            raise ValueError(f"missing or invalid pinned YuNet model: {model}")
        if device == 0:
            if "CUDAExecutionProvider" not in ort.get_available_providers():
                raise RuntimeError("CUDAExecutionProvider requested but unavailable")
            providers = [("CUDAExecutionProvider", {"device_id": 0, "gpu_mem_limit": 268435456,
                          "cudnn_conv_algo_search": "HEURISTIC", "arena_extend_strategy": "kSameAsRequested"})]
            self.provider = "CUDAExecutionProvider"
        else:
            if "CPUExecutionProvider" not in ort.get_available_providers():
                raise RuntimeError("CPUExecutionProvider is unavailable")
            providers = ["CPUExecutionProvider"]
            self.provider = "CPUExecutionProvider"
        options = ort.SessionOptions()
        options.intra_op_num_threads = 1
        self._session = ort.InferenceSession(str(model), providers=providers, sess_options=options)
        if self._session.get_providers()[0] != self.provider:
            raise RuntimeError(f"provider selection failed: expected {self.provider}, got {self._session.get_providers()}")
        self._session.disable_fallback()
        self.model = "YuNet"
        self._segment = None
        # OpenCV Zoo, revision f12e12798e8314f7c074a6656816c048dcc95b7a (Apache-2.0).
        segment = self.model_dir / 'human_segmentation_pphumanseg_2023mar.onnx'
        if segment.exists():
            if self._sha256(segment) != '552d8a984054e59b5d773d24b9b12022b22046ceb2bbc4c9aaeaceb36a9ddf24':
                raise ValueError('Unexpected person segmentation weights')
            self._segment = ort.InferenceSession(str(segment), providers=providers, sess_options=options)
            self._segment.disable_fallback()
            if self._segment.get_providers()[0] != self.provider:
                raise RuntimeError('Person segmentation provider unavailable')
        self._input_name = self._session.get_inputs()[0].name
        self._output_names = [item.name for item in self._session.get_outputs()]
        self._strides = (8, 16, 32)
        self._orb = cv2.ORB_create(nfeatures=3000, scaleFactor=1.2, nlevels=8, edgeThreshold=5, patchSize=15, fastThreshold=5)
        self._matcher = cv2.BFMatcher(cv2.NORM_HAMMING)
        self._logos: list[tuple[str, np.ndarray, np.ndarray, tuple[int, int]]] = []
        catalog = self.model_dir / "logos"
        if catalog.exists():
            paths = sorted(path for path in catalog.iterdir() if path.suffix.lower() in {".png", ".jpg", ".jpeg", ".webp", ".bmp"})
            if len(paths) > 64:
                raise ValueError("logo gallery exceeds 64 reference images")
            for path in paths:
                image = cv2.imread(str(path), cv2.IMREAD_GRAYSCALE)
                if image is None:
                    raise ValueError(f"cannot decode logo reference: {path}")
                points, descriptors = self._orb.detectAndCompute(image, None)
                if descriptors is not None and len(points) >= 8:
                    self._logos.append((path.stem, descriptors, np.float32([p.pt for p in points]), (image.shape[1], image.shape[0])))

    @staticmethod
    def contours(mask):
        outlines, _ = cv2.findContours(mask, cv2.RETR_EXTERNAL, cv2.CHAIN_APPROX_SIMPLE)
        polygons = []
        for outline in sorted(outlines, key=cv2.contourArea, reverse=True)[:12]:
            if cv2.contourArea(outline) < 36:
                break
            points = cv2.approxPolyDP(outline, 1.2, True)
            if 3 <= len(points) <= 128:
                polygons.append((points.reshape(-1) / 192).round(5).tolist())
        return polygons

    def masks(self, rgb):
        if self._segment is None:
            raise RuntimeError('PP-HumanSeg is not installed')
        image = cv2.resize(self._image(rgb), (192, 192), interpolation=cv2.INTER_LINEAR)
        tensor = (image.astype(np.float32) / 127.5 - 1).transpose(2, 0, 1)[None]
        scores = self._segment.run(None, {'x': tensor})[0][0]
        return self.contours((scores[1] > scores[0]).astype(np.uint8))

    @staticmethod
    def _sha256(path: Path) -> str:
        h = hashlib.sha256()
        with path.open("rb") as f:
            for block in iter(lambda: f.read(1024 * 1024), b""):
                h.update(block)
        return h.hexdigest()

    @staticmethod
    def _image(rgb: np.ndarray) -> np.ndarray:
        if not isinstance(rgb, np.ndarray) or rgb.dtype != np.uint8 or rgb.ndim != 3 or rgb.shape[2] != 3:
            raise ValueError("rgb must be an HWC uint8 RGB numpy array")
        h, w = rgb.shape[:2]
        if h == 0 or w == 0:
            raise ValueError("image dimensions must be nonzero")
        return rgb

    @staticmethod
    def _box(xy: np.ndarray, width: int, height: int) -> list[float]:
        x1 = float(np.clip(np.min(xy[:, 0]) / width, 0.0, 1.0))
        y1 = float(np.clip(np.min(xy[:, 1]) / height, 0.0, 1.0))
        x2 = float(np.clip(np.max(xy[:, 0]) / width, 0.0, 1.0))
        y2 = float(np.clip(np.max(xy[:, 1]) / height, 0.0, 1.0))
        return [x1, y1, x2, y2]

    def faces(self, rgb: np.ndarray) -> list[dict]:
        rgb = self._image(rgb)
        h, w = rgb.shape[:2]
        # YuNet ONNX expects 640x640 RGB float pixels; resize while preserving
        # aspect ratio, then invert that scaling when forming output boxes.
        scale = min(640.0 / w, 640.0 / h)
        nw, nh = max(1, round(w * scale)), max(1, round(h * scale))
        image = cv2.resize(rgb, (nw, nh), interpolation=cv2.INTER_LINEAR)
        canvas = np.zeros((640, 640, 3), dtype=np.uint8)
        canvas[:nh, :nw] = image
        tensor = np.transpose(canvas.astype(np.float32), (2, 0, 1))[None, ...]
        outputs = self._session.run(self._output_names, {self._input_name: tensor})
        output = dict(zip(self._output_names, outputs))
        boxes, scores = [], []
        for stride in self._strides:
            cls = output[f"cls_{stride}"].reshape(-1)
            obj = output[f"obj_{stride}"].reshape(-1)
            bbox = output[f"bbox_{stride}"].reshape(-1, 4)
            score = cls * obj
            ys, xs = np.mgrid[0:640 // stride, 0:640 // stride]
            centers = np.stack((xs.ravel(), ys.ravel()), axis=1).astype(np.float32)
            centers = (centers + 0.5) * stride
            predicted_centers = centers + bbox[:, :2] * stride
            sizes = np.exp(np.clip(bbox[:, 2:4], -10, 10)) * stride
            corners = np.empty_like(bbox)
            corners[:, 0] = predicted_centers[:, 0] - sizes[:, 0] / 2
            corners[:, 1] = predicted_centers[:, 1] - sizes[:, 1] / 2
            corners[:, 2] = predicted_centers[:, 0] + sizes[:, 0] / 2
            corners[:, 3] = predicted_centers[:, 1] + sizes[:, 1] / 2
            selected = np.flatnonzero(score >= 0.75)
            for index in selected:
                x1, y1, x2, y2 = corners[index]
                boxes.append([float(x1), float(y1), float(x2 - x1), float(y2 - y1)])
                scores.append(float(score[index]))
        if not boxes:
            return []
        indices = cv2.dnn.NMSBoxes(boxes, scores, 0.75, 0.3, top_k=5000)
        if len(indices) == 0:
            return []
        result = []
        for idx in np.asarray(indices).reshape(-1):
            x, y, bw, bh = boxes[int(idx)]
            box = self._box(np.array([[x / scale, y / scale], [(x + bw) / scale, (y + bh) / scale]]), w, h)
            if box[0] < box[2] and box[1] < box[3]:
                result.append({"label": "face", "score": float(np.clip(scores[int(idx)], 0, 1)), "box": box})
        return result

    def logos(self, rgb: np.ndarray) -> list[dict]:
        rgb = self._image(rgb)
        if not self._logos:
            return []
        gray = cv2.cvtColor(rgb, cv2.COLOR_RGB2GRAY)
        points, descriptors = self._orb.detectAndCompute(gray, None)
        if descriptors is None or len(points) < 8:
            return []
        scene_points = np.float32([p.pt for p in points])
        h, w = gray.shape
        result = []
        for label, ref_desc, ref_points, (rw, rh) in self._logos:
            pairs = self._matcher.knnMatch(ref_desc, descriptors, k=2)
            good = [a for a, b in pairs if a.distance < 0.72 * b.distance]
            if len(good) < 8:
                continue
            source = np.float32([ref_points[m.queryIdx] for m in good]).reshape(-1, 1, 2)
            target = np.float32([scene_points[m.trainIdx] for m in good]).reshape(-1, 1, 2)
            homography, mask = cv2.findHomography(source, target, cv2.RANSAC, 4.0)
            if homography is None or mask is None:
                continue
            inliers = int(mask.ravel().sum())
            if inliers < 7 or inliers / len(good) < 0.45:
                continue
            corners = cv2.perspectiveTransform(np.float32([[[0, 0], [rw - 1, 0], [rw - 1, rh - 1], [0, rh - 1]]]), homography)[0]
            if not np.isfinite(corners).all() or cv2.contourArea(corners) < 80:
                continue
            box = self._box(corners, w, h)
            if box[0] < box[2] and box[1] < box[3]:
                confidence = min(1.0, (inliers / len(good)) * min(1.0, inliers / 20.0))
                result.append({"label": label, "score": float(confidence), "box": box})
        return sorted(result, key=lambda item: item["score"], reverse=True)
