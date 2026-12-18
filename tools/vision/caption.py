"""Optional offline SmolVLM captioning via ONNX Runtime."""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import time
from typing import Any

MODEL_ID = "HuggingFaceTB/SmolVLM-256M-Instruct"
REVISION = "d039ab0d4b9311b617e8ffec1d06c8464364aeb3"
MAX_NEW_TOKENS = 96
PROMPT = "Describe the visible scene in a concise, detailed sentence. Do not guess unseen details."
ARTIFACTS = {
    "vision_encoder.onnx": "95814e6629ec465e7cf98a44edcee67abc06d41faa0d1acc410cf8a956cab488",
    "embed_tokens.onnx": "47ed7029703cff586fd719d70251324766a6591c8a58d315076b1781a65fc900",  # gitleaks:allow public model SHA-256
    "decoder_model_merged_q4.onnx": "0a6b4e72e26025c190f37e2573ea2ce3336d95670da9c4b1fa662e47cc3d94a7",
    "tokenizer.json": "5ece781dc8d2b2f3e2f289ca0ae50b17cfc27dd27bfe7971bb8241e0b964331a",  # gitleaks:allow public model SHA-256
    "preprocessor_config.json": "6cb6e36d6fcb88ca1502c4a26750715dc3e7dedddc9a8f17b27d8d167d1457e7",
    "config.json": "b70fb4bfde88df9eeebc9d8ff523733b8bf70d6c9b06c610325960e06ae9db52",
}


class ModelError(RuntimeError):
    """Caption model or runtime setup failed."""


def _manifest() -> dict[str, Any]:
    return {"model": MODEL_ID, "revision": REVISION, "sha256": ARTIFACTS}


def _digest(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            h.update(block)
    return h.hexdigest()


def _verify(model_dir: Path) -> None:
    manifest = json.loads((model_dir / "caption.json").read_text(encoding="utf-8"))
    if manifest != _manifest():
        raise ModelError("caption manifest does not match the pinned model revision")
    for name, digest in ARTIFACTS.items():
        path = model_dir / name
        if not path.is_file() or _digest(path) != digest:
            raise ModelError(f"missing or invalid model artifact: {name}")


def _load_runtime(model_dir: Path, device: int | None):
    """Load a locally provisioned model. Never download code or artifacts."""
    os.environ.update(HF_HUB_OFFLINE="1", TRANSFORMERS_OFFLINE="1", HF_HUB_DISABLE_TELEMETRY="1")
    try:
        import onnxruntime as ort
        from PIL import Image
        from tokenizers import Tokenizer
        import numpy as np
    except ImportError as exc:
        raise ModelError("install pinned requirements from caption.lock first") from exc

    providers = ["CPUExecutionProvider"]
    provider_options = None
    if device is not None:
        available = ort.get_available_providers()
        if "CUDAExecutionProvider" not in available:
            raise ModelError("CUDA requested but CUDAExecutionProvider is unavailable")
        providers = ["CUDAExecutionProvider", "CPUExecutionProvider"]
        provider_options = [{"device_id": int(device), "gpu_mem_limit": 768 * 1024**2,
                             "arena_extend_strategy": "kSameAsRequested", "cudnn_conv_algo_search": "HEURISTIC"}, {}]
    kwargs = {"providers": providers}
    if provider_options is not None:
        kwargs["provider_options"] = provider_options
    ort_options = ort.SessionOptions()
    ort_options.intra_op_num_threads = 1
    ort_options.inter_op_num_threads = 1
    ort_options.enable_cpu_mem_arena = True
    kwargs["sess_options"] = ort_options

    config = json.loads((model_dir / "config.json").read_text(encoding="utf-8"))
    tokenizer = Tokenizer.from_file(str(model_dir / "tokenizer.json"))
    preprocessor = json.loads((model_dir / "preprocessor_config.json").read_text(encoding="utf-8"))
    sessions = {}
    for name, artifact in (("vision", "vision_encoder.onnx"), ("embed", "embed_tokens.onnx"),
                           ("decoder", "decoder_model_merged_q4.onnx")):
        sessions[name] = ort.InferenceSession(str(model_dir / artifact), **kwargs)
        sessions[name].disable_fallback()
        if device is not None and sessions[name].get_providers()[0] != "CUDAExecutionProvider":
            raise ModelError(f"{name} session failed to initialize on CUDA")
    used = "CUDAExecutionProvider" if device is not None else "CPUExecutionProvider"
    if device is not None and any("CUDAExecutionProvider" not in session.get_providers()
                                  for session in sessions.values()):
        raise ModelError("CUDA session did not initialize on CUDAExecutionProvider")
    return config, tokenizer, preprocessor, sessions, Image, used


class Captioner:
    """Caption RGB images with pinned local SmolVLM ONNX artifacts."""

    def __init__(self, model_dir: Path, device: int | None = None):
        self.model_dir = Path(model_dir).resolve(strict=True)
        _verify(self.model_dir)
        if device is not None and (not isinstance(device, int) or device < 0):
            raise ValueError("device must be a non-negative CUDA device index or None")
        self._config, self._tokenizer, self._preprocessor, self._sessions, self._Image, self._provider = _load_runtime(
            self.model_dir, device)
        self.model = MODEL_ID
        self.provider = self._provider

    def _generate(self, image: Any, prompt: str) -> str:
        import numpy as np

        # SmolVLM-256M uses one 512x512 image patch for bounded, low-latency inference.
        image.thumbnail((512, 512))
        canvas = self._Image.new("RGB", (512, 512), (255, 255, 255))
        canvas.paste(image, ((512 - image.width) // 2, (512 - image.height) // 2))
        pixels = np.asarray(canvas, dtype=np.float32) / 255.0
        mean = np.asarray(self._preprocessor["image_mean"], dtype=np.float32)
        std = np.asarray(self._preprocessor["image_std"], dtype=np.float32)
        pixel_values = ((pixels - mean) / std).transpose(2, 0, 1)[None, None].astype(np.float32)
        pixel_mask = np.ones((1, 1, 512, 512), dtype=np.bool_)
        image_token = self._config["image_token_id"]
        prompt_ids = self._tokenizer.encode(
            f"<|im_start|>User:<fake_token_around_image><global-img><image><fake_token_around_image>{prompt}"
            "<end_of_utterance>\nAssistant:").ids
        # Fixed single image contributes 64 image embeddings inside image markers.
        image_positions = [index for index, item in enumerate(prompt_ids) if item == image_token]
        if len(image_positions) == 1:
            at = image_positions[0]
            prompt_ids = prompt_ids[:at] + [image_token] * 64 + prompt_ids[at + 1:]
        ids = np.asarray([prompt_ids], dtype=np.int64)
        mask = np.ones_like(ids)
        tc = self._config["text_config"]
        layers, heads, dim = tc["num_hidden_layers"], tc["num_key_value_heads"], tc["head_dim"]
        past = {f"past_key_values.{i}.{kv}": np.zeros((1, heads, 0, dim), dtype=np.float16)
                for i in range(layers) for kv in ("key", "value")}
        generated = []
        features = None
        position = (np.cumsum(mask, axis=-1) - 1).astype(np.int64)
        decoder = self._sessions["decoder"]
        input_ids = ids
        attention = mask
        for _ in range(MAX_NEW_TOKENS):
            embeds = self._sessions["embed"].run(None, {"input_ids": input_ids})[0]
            if features is None:
                features = self._sessions["vision"].run(["image_features"], {
                    "pixel_values": pixel_values, "pixel_attention_mask": pixel_mask})[0]
                embeds[ids == image_token] = features.reshape(-1, features.shape[-1])
            feed = {"inputs_embeds": embeds, "attention_mask": attention,
                    "position_ids": position, **past}
            outputs = decoder.run(None, feed)
            logits, present = outputs[0], outputs[1:]
            token = np.argmax(logits[:, -1, :], axis=-1, keepdims=True).astype(np.int64)
            generated.append(int(token[0, 0]))
            if generated[-1] in (tc["eos_token_id"], self._tokenizer.token_to_id('<end_of_utterance>')):
                break
            input_ids, attention = token, np.concatenate((attention, np.ones_like(token)), axis=1)
            position = position[:, -1:] + 1
            for i, key in enumerate(past):
                past[key] = present[i]
        return self._tokenizer.decode(generated, skip_special_tokens=True)

    def describe(self, rgb) -> str:
        """Return concise caption for HWC RGB uint8 NumPy pixels."""
        import numpy as np

        if not isinstance(rgb, np.ndarray) or rgb.dtype != np.uint8 or rgb.ndim != 3 or rgb.shape[2] != 3:
            raise ValueError("rgb must be an HWC uint8 NumPy array with three channels")
        if not rgb.shape[0] or not rgb.shape[1] or rgb.shape[0] * rgb.shape[1] > 40_000_000:
            raise ValueError("rgb dimensions must be nonempty and at most 40 megapixels")
        image = self._Image.fromarray(np.ascontiguousarray(rgb), mode="RGB")
        result = self._generate(image, PROMPT).strip()[:1024]
        if not result:
            raise ModelError("caption model returned empty text")
        return result


def benchmark(model_dir: Path, image_path: Path, device: int | None, repeats: int) -> dict[str, Any]:
    """Report reproducible cold-load and warmed inference timing."""
    import numpy as np
    from PIL import Image

    image = np.asarray(Image.open(image_path).convert("RGB"), dtype=np.uint8)
    start = time.perf_counter()
    captioner = Captioner(model_dir, device=device)
    load_seconds = time.perf_counter() - start
    timings = []
    for _ in range(repeats):
        started = time.perf_counter()
        captioner.describe(image)
        timings.append(time.perf_counter() - started)
    return {"model": captioner.model, "provider": captioner.provider,
            "load_seconds": load_seconds, "warm_seconds": timings,
            "mean_warm_seconds": sum(timings) / len(timings), "repeats": repeats}


if __name__ == "__main__":
    import argparse
    parser = argparse.ArgumentParser(description="Benchmark local SmolVLM captioning")
    parser.add_argument("model_dir", type=Path)
    parser.add_argument("image", type=Path)
    parser.add_argument("--device", type=int)
    parser.add_argument("--repeats", type=int, default=3)
    args = parser.parse_args()
    if not 1 <= args.repeats <= 20:
        parser.error("--repeats must be in [1, 20]")
    print(json.dumps(benchmark(args.model_dir, args.image, args.device, args.repeats), indent=2))
