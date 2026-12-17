# ADR-0121: Separate clocked bus identity from worker ownership

- **Status:** Proposed, R3. Extends [ADR-0110](ADR-0110-patch-panel.md); retains the [ADR-0120 evidence gate](ADR-0120-gpu-demand-reservations.md).
- **Issue:** [#768](https://github.com/conspect-studio/conspect/issues/768).
- **Date:** 2026-12-17.

## Context

The same editor label can denote several different signals. A layout can use a resized picture, while a confidence monitor must see the actual compressed output. A take can replace a cell owner without changing the cell name. Using an output label as a cache key can therefore deliver the wrong content; creating a separate transcode for every consumer wastes work and adds delay.

## Decision

1. Give each logical bus a node, producer, stage, plane and track. Distinguish original packets, selected service, formatted encoder input and encoded output. Existence is not permission, availability or patchability. Advertise only supported operations, check every object in the resolved closure and reject unproved live bindings. A layout instance is an independent snapshot, not a reference that follows later template edits.
2. Resolve the logical address into a generation and a work key. Share only equivalent immutable publications and transforms. Keep the selected owner's identity, colour, geometry, sampling and timing in the equivalence decision. A caller cannot declare equivalence. A monitor of encoded quality cannot use pre-encode pictures.
3. Derive output timestamps and sample boundaries from absolute ticks on one rational timeline. Never increment a rounded samples-per-frame value. Resolve linked changes together. Refuse instantaneous cycles. A supported delayed edge reads the exact earlier tick from bounded storage, or reports a gap; it cannot recursively sample the current graph. Do not guess a new sample time on exhaustion.
4. Allocate detached history off clock. Charge each physical pool once through its last image, including retired readers. Use a run-local formatted subtotal plus logical peak feedback demand for planning and a separate process-wide allocation cap. Summing the physical cap's usage and the planned layout footprint would count live layout allocations twice. A successful plan does not reserve cross-run headroom.
5. Fence temporary video returns with a process-local review over the run, both landing ticks, wall publication generation, resolved content and cost. Recheck before enqueue and at the routing boundary. Cancellation and boundary acceptance compete for one atomic decision. Release revokes the reader, not packets already sent. Keep submission off by default. These leases do not change saved layouts.

## Consequences and checks

Do not equate a logical work reduction with measured GPU savings or a timely packet. The [design and measurements](../architecture/media-fabric.md) separate the paired CPU layout, host history and hardware transcode trials. The hardware trial still downloads the resized host image. UUID pinning and payload estimates do not establish a calibrated admission controller or seamless migration. Neither external clock acquisition nor inter-node transport follows from the node namespace.

Before enabling a new route, test stale plans, source loss, stalled readers, owner changes, same-wall replacement, exact packet and sample times, and overload refusal. Keep unverified monitor, data-plane and placement combinations unavailable. In particular, keep experimental returns disabled on production hosts pending combined work and downstream retention evidence.

## Recovery

For an experimental return, release its operation and check the next live wall proof and actual decoder output. Do not treat release as a flush. Disable the experimental flag on the next controlled start. For a binary rollback, retain the previous binary and configuration, including a pre-change copy of the layout store. Check that saved bindings and feedback documents are readable by the target version before restart. Follow the [production runbook](../runbooks/production-deploy-and-rollback.md); verify clock progress and media, not just process state.
