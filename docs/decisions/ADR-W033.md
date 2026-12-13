# ADR-W033: bounded, operator-armed visual routing (#804)

Status: accepted for this slice · 2026-12-13

## Context

An operator wants a sustained banner to select an input, not an autonomous service that can take a source after logout. A still can be held after the signal dies. OCR can be wrong even when text looks clear. The general-purpose Mirage WASM probe took seconds per image; it is not suitable for the sampling interval.

## Decision

Use a local English Tesseract worker only while the operator explicitly watches inputs. See the [design and failure plan](../architecture/visual-routing.md). Use the same JPEG for OCR and the normal thumbnail, one frame per second per selected input at most, with serial work and no backlog. Reuse a single bounded canvas. Only a published output PTS can advance the preview prune watermark. With `X-Multiview-Observe: 1`, the `X-Multiview-Frame-Ns` header reports the latest producer timestamp from the same ring entry as the picture. Repeated or regressing timestamps interrupt evidence. A missing header disables qualification. It is a relative timestamp, not UTC or a guarantee of semantic correctness.

Use separate dwell histories per input and require both media and monotonic elapsed time. An interruption resets pending evidence; it cannot undo a latched action. If multiple banners qualify, process in selection order. These are independent events, not a simultaneous transaction. Existing authorisation, layout optimistic concurrency and switcher protection remain authoritative. Do not apply a stored layout to an unrelated output.

## Consequences

No new engine actor, permanent OCR queue, cloud API or server-side rule storage. The operator must keep Monitoring visible. Missing stamps or high latency prevent qualification rather than relaxing the dwell time. The browser cannot guarantee what happened between samples. For high-risk operations observe first, then use Preview. Persistent multi-user automation would need separate ownership, admission and arbitration decisions.
