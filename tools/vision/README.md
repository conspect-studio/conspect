# Optional vision worker

Requires Python 3.11+, glibc Linux x86-64 for the pinned native runtime wheel, and ample disk/RAM. It is deliberately optional; the core Rust engine gains no Python dependency. `Models` requires two separately provisioned Cactus artifacts. It never downloads or makes network requests during inference. Run provisioning explicitly while online:

```sh
python3.11 -m venv .venv-vision
.venv-vision/bin/python -m pip install --upgrade pip
.venv-vision/bin/python tools/vision/install.py \
  --python .venv-vision/bin/python \
  --model-dir /opt/conspect/vision-models \
  --runtime-wheel /path/to/cactus_runtime-4.2.2-py3-none-manylinux2014_x86_64.whl
```

The runtime wheel must have SHA-256 `b4dd0d35c755825046cb35590f340d55acdae2b1521dccc571349049446a5944`; the installer refuses other bytes. `cactus-runtime` does not publish as a standalone PyPI project. Python dependencies and hashes live in `requirements.lock`. Mirage and Needle weights are fetched from fixed Hugging Face revisions and SHA-256 verified before atomic publication; don't commit these large model blobs. Instantiate with `Models(Path("/opt/conspect/vision-models"))`. Provisioning is the only network-enabled activity. `--verify-only` checks exact model and installed package versions without network access.

`describe(jpeg: bytes, labels: list[str])` accepts a JPEG up to 16 MiB and at most 40 megapixels, labels max 64×128 characters. Output is structured scene strings, normalized 0..1000 bboxes and polygon component coordinates, OCR entries, relations, bounded event strings, optional classification and a human-readable embedding/search summary. Cactus is a probabilistic model: category scores are not calibrated confidence and extracted answers may be wrong. Its raw `reasoning` field is discarded. `embed(text)` returns exactly 12,288 bytes: normalized little-endian float32[3072]. CPU native inference uses two threads; no GPU is required. Probe measurements on the supplied Linux x86-64 environment: initialization <0.4 s per model; 1280×720 synthetic feed description 6.0 s bare Mirage / 7.8 s including classification (13 returned objects, 5 OCR strings); embedding 0.06 s; peak RSS 160–173 MiB. Latency varies by hardware and image dimensions.

Run `python -m pytest tools/vision/test_models.py` in an environment with pytest installed and provisioned weights. Set `VISION_MODEL_DIR` to the verified model directory and `VISION_TEST_IMAGE` to a clear banner image with Latin text. The standard-library tests (`python3 -B -m unittest tools.vision.test_worker tools.vision.test_store`) need no models. See the [service runbook](../../docs/runbooks/local-vision.md) for the runtime limits and ISO protocol.
