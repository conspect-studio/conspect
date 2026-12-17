# ADR-W035: Explicit disposable Windy preview retention

- **Status:** Proposed
- **Area:** Web/API / Engine storage
- **Date:** 2026-12-17
- **Source:** [Issue #817](https://github.com/conspect-studio/conspect/issues/817)

## Context

The durable capture store has a hard capacity. Manual recordings are durable user work. Age, fill refresh, scheduled status, or a preview screen do not prove that an artifact is disposable. Existing scheduled retention requires verified manifests, durable settlement evidence, lease checks, and durable reference snapshots.

## Decision

Manual capture accepts an explicit `disposable_preview` flag. Absent or false means protected. Old records and scheduler-created captures remain protected. This flag applies to committed artifacts only; transient preview behavior does not change. Persist the marker before artifact publication, and persist settled evidence only after durable success.

Cleanup requires affirmative intent and evidence, exact owner/fill/job/generation correlation, non-latest status, no active lease, no external durable reference, and no pending correlated request. Keep the newest two eligible artifacts per exact owner/fill. Remove journal evidence and history before store unlink. Unknown state or any failed check preserves files. Provide fill-authorized quota, dry-run, and bounded explicit cleanup operations.

## Rationale

The opt-in is reversible and per capture. Missing fields in old manifests default to protected. Cleanup runs through the single serialized store worker. The management route requires object authorization and never exposes a whole-store listing.

## Alternatives considered

| Alternative | Rejected because |
| ----------- | ---------------- |
| Infer disposal from age or preview display | Neither proves operator intent. |
| Mark existing or scheduled clips disposable | This could reclaim protected manual work. |
| Delete files directly from the API | This bypasses store locks, leases, manifest checks, and durable quota accounting. |

## Consequences

Quota may remain full when artifacts are pinned, referenced, latest-good, unsettled, or not opted in. Operators may need multiple bounded cleanup calls. Rollback code ignores the new field and does not claim old artifacts are disposable. No rendered screen, engine bus, Android code, legal content, or production deployment changes.
