# Monitor wall failure fence (#799)

Status: bounded implementation; full R3 acceptance remains open.

## Scope and behavior

The monitor wall worker owns a separate cadence, composition path, encoder, and optional rendition registration. If opening or encoding fails for a factory generation, later ticks must stop before composition. A different factory generation may retry. A cell edit alone must not retry a failed factory. On healthy sessions, cell-set changes retire the old registration and its viewer leases, clear its published geometry and picture, then open with the current cell dependencies.

The wall remains warm at cadence while healthy, including with zero viewers. This preserves current readiness. It does not establish that warm idle work is acceptable, or provide an idle-viewer optimization. No source demand changes, and the program output clock and its consumers remain separate from wall composition.

## Evidence status

This change moves the existing failure-fence check before `compose`. It does not add injectable open/midstream failures or a composition counter. It does not prove new-generation recovery, held-slot retirement, cell-edit behavior after failure, or authorized dependency cleanup under fault. It provides no paired measurements for CPU, allocations, sessions, or first-IDR at zero, one, and many viewers. It provides no chaos/soak evidence, rehearsed recovery, or three-lens cross-vendor review. Those acceptance items remain unmet; do not deploy or claim full acceptance on this evidence.

## Required follow-up

1. Add deterministic open and encode fault injection and a compose counter. Prove no composition after failure for the disabled factory, and recovery after factory replacement.
2. Exercise held picture slots, cell edits, registration retirement, and exact authorized dependencies through failure and recovery.
3. Capture paired resource and continuity evidence at zero, one, and many viewers; measure first-IDR and encoder sessions.
4. Run relevant output-clock and isolation chaos/soak tests, and rehearse rollback.
5. Obtain the required independent three-lens R3 review on the exact candidate.
6. Deploy only when all exact production runbook gates pass; verify the exact reviewed change on mda001 with live service, UI, health, and media checks.
