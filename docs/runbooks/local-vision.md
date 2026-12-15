# Local Vision: installation, verification and rollback

The optional Vision service is a separate process. The engine does not require Python, a native model or a GPU to compile or start. The integration uses a local Unix socket, not a public inference endpoint. The service is for a trusted, single-installation operator group. Metadata can include sensitive OCR and image descriptions. The default is off. Do not enable on a shared system that reuses source IDs across tenants.

## Provision

Use the merged engine/UI SHA and the same revision of `tools/vision`. The tested host is Linux x86-64 glibc with CPython 3.13. Install into a new, empty versioned directory, never the live target. The example assumes the engine runs as `operations`; adapt the worker account to the engine account on another host. Run the download/build steps as an unprivileged user. Check local policy for the Apache-2.0 Cactus models and runtime before distribution. Do not commit model files, databases or secrets.

```sh
set -eu
SHA=$(git rev-parse HEAD)
BASE=/opt/conspect-vision
RELEASE=$BASE/$SHA
sudo install -d -m 0755 "$BASE"
test ! -e "$RELEASE"
sudo install -d -m 0755 -o "$(id -un)" "$RELEASE"
mkdir -p "$RELEASE/tools/vision"
cp tools/vision/*.py tools/vision/requirements.lock "$RELEASE/tools/vision/"
python3 -m venv "$RELEASE/venv"
wheel=cactus_runtime-4.2.2-py3-none-manylinux2014_x86_64.whl
curl --fail --location "https://huggingface.co/Cactus-Compute/cactus/resolve/d5ad8824d2f5305114f9b2eceb1e7c682b4edfc1/releases/4.2.2/python/$wheel" -o "$RELEASE/$wheel"
"$RELEASE/venv/bin/python" -B tools/vision/install.py --model-dir "$RELEASE/models" --runtime-wheel "$RELEASE/$wheel"
"$RELEASE/venv/bin/python" -B tools/vision/install.py --model-dir "$RELEASE/models" --verify-only
"$RELEASE/venv/bin/python" -m pip check
sudo chown -R root:root "$RELEASE"
sudo chmod -R a+rX "$RELEASE"
```

An offline deployment may pre-stage the exact wheels and model files, verify the same checksums, and set `PIP_NO_INDEX=1` and `PIP_FIND_LINKS` to the private wheel directory. Provisioning needs the network only for missing files. Do not run downloads from the service. Keep a record of the previous `current` target, unit and drop-in before any change. Refuse an existing `current` that is not a symlink. For first install:

```sh
sudo ln -s "$RELEASE" "$BASE/current"
sudo install -m 0644 deploy/systemd/conspect-vision.service /etc/systemd/system/conspect-vision.service
sudo systemctl daemon-reload
sudo systemctl enable --now conspect-vision.service
systemctl is-active conspect-vision.service
sudo test -S /run/conspect-vision/worker.sock
```

Install the following in `/etc/systemd/system/conspect.service.d/40-vision.conf`, after checking that this path is unused. Run `sudo systemctl daemon-reload`. Apply at the next coordinated engine restart per [production deployment](production-deploy-and-rollback.md). Do not add `Requires=`: failure of the AI process must not stop Program. No application credential goes to the worker. The default unit limits CPU, I/O, RAM, tasks, file writes and network access. Review these limits against actual program deadlines; stop the worker first under pressure.

```ini
[Service]
Environment=CONSPECT_VISION_SOCKET=/run/conspect-vision/worker.sock
```

## Verify

Open Monitoring → Vision · Inspect and search. Pick a running camera. **Inspect frame** samples one JPEG and can start an idle input; retry once a picture arrives. Use a Latin-script banner for OCR. The language selector controls the description, not the writing system. Select a detection, then enable Masks. Predictions, including fields and labels, require human verification. Optional comma-separated classes, headline and people count invoke a separate form inference; no labels means no classification. No change to automatic visual routing or Program.

**Save metadata** commits the exact result within five minutes (16 pending records shared; oldest first). **Start watch** samples serially with the chosen delay after each completed sample. It saves metadata and emits one local alert per continuous phrase match. Hiding the tab, closing the panel or changing credentials stops it; an already submitted save may finish. A busy worker or missing picture skips up to two samples before stopping. Cached synthetic stills and held pictures are not fresh inputs. The index contains model observations and normalized text embeddings, not images, audio or video. All authorized readers of that source can search. Use Search metadata with an empty query for recent records or select literal or semantic search. Semantic results are rankings, not proof of a match. Export JSON for a record. Admin deletion is per source; clear before reusing an input ID. Verify the service by checking Program counters, memory and CPU before and after a sample. No external model endpoint should receive requests.

## Progressive inspection and resource limits

A manual inspection shows the sampled JPEG as soon as it arrives. No boxes or Save action appear until the metadata for that picture arrives. Switching tabs no longer discards a manual result. The browser stops waiting at 60 seconds. An already submitted operation can finish after disconnection: check saved observations before repeating a write. Never replay a POST automatically. A timeout or worker failure removes the provisional image. A stopped worker cannot affect Program.

Full analysis remains the default. **Skip text for faster manual inspection** excludes OCR from this sample, not from Watch or headline extraction. `ocr_skipped:true` in the saved record distinguishes missing OCR from a negative detection. For a banner test, compare one full inspection with one manual inspection with text off. Check that Watch still reports the banner. The worker verifies weights at startup, then loads Mirage on first image and starts Needle on first embedding. Allow cold-start time on the first request of each kind. An exact repeat can reuse one prediction for up to 60 seconds only when the JPEG SHA-256, source, principal, epoch, ordered labels, language, fields and text mode all match. It keeps no image. Embedding reuse also requires an identical summary and the same source, principal and epoch. Clear invalidates reuse for that source. Each new observation still has its own time and handle or database ID.

Clients can request `Accept: application/vnd.conspect.inspection.v1` for `op:inspect`. The no-store response contains a big-endian u32 size, the exact JPEG (1–4194304 bytes), then another big-endian u32 size and UTF-8 JSON (1–2097152 bytes). TCP boundaries are irrelevant. The second record is either the original source-scoped result without `jpeg` or `{"status":503}` (example of a late failure). Check it even on HTTP 200. Reject truncated or extra bytes. Pre-capture errors keep their HTTP problem responses. The default JSON API retains base64 JPEGs. The new UI accepts old JSON for normal requests. Deploy the worker, server and UI together before using `skip_ocr`; old servers reject unknown options. Do not buffer this route at a reverse proxy.

## ISO handoff

`POST /api/v1/vision/{id}` uses the existing authenticated source scope. Operator: `inspect` and `save`. Read: `search`, `get`, `segment`. Administrator: `clear`. For segment lookup use JSON such as `{"op":"segment","epoch":"source:<run-uuid>:<generation>","first_pts_ns":"3000000000","end_pts_ns":"5000000000"}`. Use the exact epoch of the saved record and a shared source clock. `pts_ns` and `offset_ns` are decimal strings; the end is exclusive. Split requests on 413 (maximum 32 observations and 2 MiB per reply). A `producer:` epoch cannot be attached to a recording. Capture UTC is server sample time, not a seek timestamp. A new input open, seek, loop, backwards PTS or observed event-clock mapping change starts a separate epoch. The ISO writer must retain this exact timeline identity and normalized ingest time (or decoded file PTS), not assume that raw packet PTS matches; this service neither records nor reconstructs missing frames. Do not join on wall time alone.

## Retention and rollback

The SQLite file is `/var/lib/conspect-vision/vision.db`, private to the worker account. The oldest entries expire across the server at 2,048 records or sooner to keep database pages within 64 MiB. Leave additional space for the rollback journal. Do not copy a live SQLite file; use the SQLite backup API. Version changes isolate older embeddings. Clear source metadata via the admin action, not by deleting production files. No secret to rotate; replace model artifacts only via new verified releases. To disable, stop and disable `conspect-vision.service`, restore the previous engine drop-in or remove only the one just installed, reload systemd, then perform a controlled restart. A stopped worker returns an unavailable status while the engine remains operational. Retain old release and data for rollback. Restore the old symlink and unit before restarting the worker if applicable.
