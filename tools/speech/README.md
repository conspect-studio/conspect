# Offline speech worker

This optional process transcribes English speech and estimates one dominant
voice per chunk. It does not split overlapping speech, align words, authenticate
people or prove who spoke. Do not use speaker estimates for routing or access.

## Install and test

Use a **separate** Linux x86-64 CPython 3.13 environment. From the repository root:

```sh
uv venv --python /usr/bin/python3 "$VENV"
uv pip install --python "$VENV/bin/python" --only-binary :all: --require-hashes \
  -r tools/vision/gpu.lock -r tools/speech/extra.lock
python3 tools/speech/provision.py --models "$MODELS" --fixtures
```

The installer checks exact sizes and SHA-256 digests. It refuses a different file at
an existing path. For an upgrade, provision a fresh versioned directory. Only
the installer needs network access. Mount the scripts and weights read-only for
the worker. It verifies models again before opening the socket. `--fixtures`
also downloads `0.wav` and `1.wav` to the models directory; omit it for runtime.

* Speech: [NVIDIA English NeMo Conformer CTC Small, sherpa-onnx export](https://huggingface.co/csukuangfj/sherpa-onnx-nemo-ctc-en-conformer-small/tree/808a1d9d688b060b008b4fb50817e0b1cb51e572), Apache-2.0 per export model card. `model.onnx`, `tokens.txt`; test recordings under `test_wavs/`.
* Speaker verification: [WeSpeaker team, VoxCeleb ResNet34-LM](https://huggingface.co/Wespeaker/wespeaker-voxceleb-resnet34-LM/tree/f0c48c298fd835726c27956a5d617bad7115627e), [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/), unmodified `voxceleb_resnet34_LM.onnx`.

Use the dedicated account with a pre-created private socket directory and a
different private state directory (both 0700). Disable network, core dumps and
unnecessary device access. Grant the selected card, nvidiactl and nvidia-uvm only.

```sh
export OPENBLAS_NUM_THREADS=1 OMP_NUM_THREADS=1
export CUDA_VISIBLE_DEVICES="$GPU_UUID"
"$VENV/bin/python" -B -s tools/speech/worker.py --models "$MODELS" --state "$STATE" --socket "$SOCKET"
```

Each graph requires CUDA as its primary provider. The worker disables inference
fallback; ORT may schedule shape operations on the CPU. Both graphs run before
admission. CPU feature extraction uses 80-bin Kaldi log Mel banks. ORT CUDA
arena limits are 512 MiB for ASR and 256 MiB for speaker inference. These are
not total VRAM limits: account separately for the context, libraries and scratch
space. Verify the 2 GiB resident budget with `nvidia-smi` under actual load.
The worker requires 3584 MiB free to start and sheds inference under 1536 MiB
free or at 82 °C. List and Forget remain local under GPU pressure.

Use a disposable state directory for the GPU smoke test. The probe creates and
removes a temporary label from the two public fixtures. The test uses a disjoint
recording interval of the same reader and a different reader as a negative.

```sh
python3 tools/speech/smoke.py --models "$MODELS" --socket "$SOCKET"
```

For CPU-only CI, use an isolated test venv with `onnxruntime==1.23.2`,
`numpy==2.2.6`, `kaldi-native-fbank==1.24.0` and `pytest`. Run
`SPEECH_TEST_MODELS="$MODELS" python -m pytest -q tools/speech/test_speech.py`.
No production CLI switch permits CPU fallback.

## Protocol and retention

The trusted control service owns source authorization and explicit speaker
consent. The private 0600 Unix socket accepts one request per connection:
big-endian u32 metadata length, UTF-8 JSON (≤4096 bytes), big-endian u32 PCM
byte count, then signed little-endian mono PCM16 at 16 kHz. No WAV headers.
One big-endian u32 byte length and JSON reply. The worker handles one request
at a time, with a small listen backlog and a two-second total read deadline.

Metadata includes `source` (opaque, ≤256 UTF-8 bytes), `op`, and `name` for
`enroll` or `forget` (printable, ≤64 UTF-8 bytes, no reserved speaker aliases).
`transcribe` accepts 1–6 seconds, preferably four. `enroll` accepts 5–15 seconds
of explicit, vetted, single-speaker speech; mismatched windows or insufficient
speech fail. Duplicate names or similar voices require explicit removal first.
`list` and `forget` require zero PCM bytes. Forget is idempotent.

Replies contain `text`, `speaker`, `score`, `identified`, `model`, `provider`,
`ms`, `names`, or only `error`. `score` is the best enrolled cosine similarity
clipped to [0,1], **not** a probability. A named match requires ≥0.65 and a
≥0.10 lead over the runner-up. This is a conservative heuristic, not a measured
false-accept guarantee. Quiet input returns empty text. Short or ambiguous input
can return `Unknown` or an anonymous `Speaker N`. Anonymous labels can reset
after inactivity, edits or restart. Never infer identity from their number.

The worker never writes PCM or transcripts. The private SQLite database stores
only source, consented name and normalized voiceprint (64 labels per source,
1024 total). Voiceprints are sensitive biometric data. Use encrypted storage,
exclude it from routine backups, and revoke labels before reusing a source ID.
`forget` deletes the label with SQLite secure deletion enabled; this does not
erase pre-existing snapshots. Anonymous embeddings stay in process memory
only, up to 16 per source across 64 sources, with 120 seconds of inactivity
expiry. No embedding is returned to the caller.
