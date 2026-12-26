# Operator-change restart classification (issue #744)

The shared write-before-apply / validated-restore / fail-closed shape every
sub-issue below should follow is proposed in
[`runtime-intent-restart-protocol.md`](runtime-intent-restart-protocol.md).
That note is a design proposal, not an implementation; it does not change this
table's classifications.

Observation vs intent: device status, discovery, cast sessions, pollers and process caches are observations and need no restart guarantee; operator intent (a change the operator expects to remain after restart) does. The memory-only rows below are intent.

Scope: focused static source trace at `origin/main` `e18880116e6f25a233ac9df6f3fe73f2d081d084`. “Persisted” means durable accepted intent or an explicit durable snapshot is restored at boot; `active.toml` alone is observational and fail-soft. This is not a complete trace of every AppState field or runtime test.

| Store / operator operation | Classification | Source evidence / restart behavior |
|---|---|---|
| Sources, outputs, overlays, probes, devices, sync groups; layout and audio-routing definitions | Persisted/restored for modeled config runs | Mutation routes call `boot_model::commit_resource` / desired commits. `config.rs::compose_document` reads accepted envelope; `desired.json` restores over stale `active.toml` (`live-durable-desired-state.md`). In store-only runs no boot model exists and `commit_resource` is a no-op. `AppState::new` uses in-memory stores: store-only deployments do not have durable restart guarantees. |
| Salvo and tally-profile definitions | Persisted/restored for modeled runs | `state.rs` seeds ordinary stores; `config.rs::insert_store_backed_sections` composes live store state into `active.toml`; accepted envelope paths support durable commits. |
| Mixer input patch and selected transition | Persisted after applied outcome, modeled runs | `patch.rs::persist_relay` persists changed input table/transition via desired config after engine outcome. |
| Output routing and subtitle slots | Persisted after applied outcome, modeled runs | `output_routing.rs` outcome relay calls `persist_route`; subtitle persistence queue writes slots. Cast-output takes are deliberately ephemeral; boot takes are not re-persisted. |
| Fill-refresh API schedules | Persisted/restored when state directory is configured | #743 implementation in `fill_refresh.rs`; write before apply, validated restore; route reports absent persistent support rather than treating memory as durable. |
| Device status, discovery inventory, driver facets, pollers | Runtime observations / ephemeral by design | `AppState` documents status/discovery/driver registries as runtime-only; discovery hints require explicit adoption. Device `desired_mode` is config; `/set-mode` dispatches convergence but does not update that config. |
| Cast sessions | Ephemeral by design | AppState describes sessions as runtime-only, excluded from config export; “save as device” promotes separately. |
| Switcher PGM/PVW selection (selection/cut/auto) | Memory-only operator change (confirmed) | `patch.rs:121` explicitly says PGM/PVW selections are not persisted; `persist_relay` persists inputs and transition only. ADR-M012 §8 describes an opt-in warm-restart snapshot as design, not implemented. |
| Switcher keyer on-air/tie/arm state | Memory-only operator change (confirmed) | `switcher_keyers.rs:1814` explicitly says on-air state is never written; persistence helper writes keyer definitions only. |
| Graphics channel cue/take/clear/next playout | Memory-only operator change (confirmed) | `routes/graphics.rs` calls `GraphicsHub` playout verbs and audits; module documents live PVW/PGM state in process memory; config commits cover definitions, not playout. |
| Manual tally overrides | Memory-only operator change (confirmed) | `routes/tally.rs` updates `OverrideRegistry` after command enqueue; registry is a Mutex-backed map with no persistence; profile definitions are distinct and durable. |
| Mesh relay opt-in | Memory-only operator change (confirmed) | `/mesh/relay` calls `MeshState::set_relay_enabled`; `MeshState::new` initializes declined and holds state in an `RwLock`; no durable write/boot restore in traced route/state path. Peer inventory itself is ephemeral observation. |
| Telemetry consent | Memory-only operator change (confirmed) | `/telemetry/consent` calls `ConsentState::apply`; state is a Mutex-backed record defaulting off; no durable write/restore in traced path. |
| Alarm acknowledgements | Memory-only operator change (confirmed) | `/alarms/{id}/ack` calls repository `acknowledge`; AppState default is `InMemoryAlarmStore`. A `SqliteAlarmStore` type exists, but the audit did not verify production wiring/boot restoration; classify deployment wiring as unresolved, not durable. |
| Lease install via `/licence/lease` | Durable operator intent for this API producer: validated, persisted into the boot-watched lease directory before apply; fails closed on pre-replacement storage error (#758) | `routes/licence.rs` uses `LeaseStore::install_binding_durable` to validate, persist with `watcher::persist_binding`, and publish under the store transaction. Boot watcher restores it. `503 lease_durability_uncertain` means the file is visible and live state is reconciled/applied, but crash durability is unconfirmed; retry the same binding. This guarantee applies only to this endpoint. Heartbeat renewals still call `install_binding` (ADR-0096's sole client output), which currently publishes only the in-memory store and is not written to the lease directory; they must be renewed after restart. ADR-0096 does not define their persistence policy, and issue #758 does not change this separate producer's contract. |
| Routing `/routing/{video,audio,subtitle}/take`, `/commands/swap` | Memory-only operator change (confirmed) | Routes only submit `Command::RouteVideo/RouteAudio/RouteSubtitle/SwapSource` and audit; no persistence call in `routes/routing.rs`, `routes/mod.rs` or consumers in `multiview-control`/`multiview-cli`. Contrast `/routing/output/take` and `/patch/take`, which persist via `persist_route`. |
| Device `/devices/{id}/set-mode` | Memory-only operator change (confirmed) | `devices::set_mode` audits and dispatches `PollerControl::SetMode`; it never updates configured `desired_mode`. Request is lost on restart or when no poller runs. |
| Source demand `/sources/{id}/start`, `/sources/{id}/stop` | Memory-only operator change (confirmed) | `routes/sources.rs` calls `source_demand` start/stop and audits; no `commit_resource`. Source definitions/activation config are separate and persisted. |
| Source recording `/sources/{id}/recording/arm`, `/sources/{id}/recording/disarm` | Memory-only operator change (by design of the first step, #95) | `source_recording.rs` starts and ends a recorder and audits. A recording that must come back after a restart is set with `iso.armed` in the source, which is persisted with it. |
| Program output `/commands/start`, `/commands/stop` | Memory-only operator change (confirmed) | `cmd_start`/`cmd_stop` submit `Command::Start/Stop` only; no durable run/stop intent. Product intent for run state must be decided in the subissue. |
| Windy Premium account (`web_capture/windy_account.rs`) | Persisted (durable) | Credential only in owner-bound encrypted vault; state file holds vault ref and verify verdict; state is published in memory only after `persist` succeeds, storage failure returns `AccountError::Storage`. Not a memory-only gap. Restart test not verified in this audit. |
| Media-player load binding journal (`multiview-cli` `player::BindingJournal`) | Persisted (durable, observed by static trace) | `pipeline.rs` recovers the previous binding from the journal at boot; finalize failure warns and boot recovers the previous binding. Distinct from transport state below. |
| Process `IdempotencyStore` (`concurrency.rs`) vs web-capture idempotency ledger (`web_capture_store.rs`) | Process store: ephemeral by design (dedupe cache); capture ledger: durable | `IdempotencyStore` is a Mutex `HashMap` in `AppState`; keys are forgotten on restart, so a retried non-capture command may re-execute. Capture ledger (`durable(path)`, reserve/complete/abandon) is durable. Whether process-level dedupe must survive restart is a product decision, not an operator-intent store. |
| Media-player transport play/pause/stop/cue/seek | Memory-only operator change (confirmed by trace; no restart test run) | `routes/media_players.rs` only submits transport verbs; the binding journal restores loaded asset/binding, not transport state. Tracked in #759, which decides whether transport state is operator intent. |
| `active.toml` Running snapshot | Persisted but fail-soft, not authoritative accepted intent | `persist_running_now` validates and atomically writes a composed snapshot; startup/debounce/shutdown failures only warn and continue. Accepted `desired.json` outranks it for modeled intent. |
| Audit/account audit, config revisions, pending actions, tickets/data requests/support bundles, alarm/warning mirrors | Ephemeral by default / backend-dependent | `AppState::new` uses in-memory repositories for audit/account-audit, config-version, pending-actions, tickets, and data requests. Alarm SQLite exists but default is memory. These are records/history/queues, not automatically operator runtime configuration; persistence is a separate retention/product contract. |
| Device-pattern state, salvo live recall legs | Unknown | This focused source pass did not verify a complete write/restore path. Do not assert durable or memory-only pending targeted trace. |

## ADR-M012 boundary

ADR-M012 is Proposed; management-capability-matrix §2.11 says the switcher/media domain is designed and not implemented. ADR-M012 §7 explicitly keeps live switcher state out of config; §8 proposes (but does not implement) an opt-in persisted warm-restart snapshot. It covers switcher/media domain only and is not the AppState-wide restart guarantee requested by #744.

## Confirmed issue breakdown

Not fixed by this docs slice; no implementation is claimed. Subissues (linked to #744 as GitHub sub-issues, verified via the GraphQL `subIssues` field), each requiring durable write-before-apply, validated boot restore, fail-closed behavior on storage failure, and a restart regression test:

| # | Operation |
|---|---|
| #747 | Switcher PGM/PVW selection, cut, auto |
| #748 | Switcher keyer on-air/tie/arm state |
| #749 | Graphics channel playout |
| #750 | Manual tally overrides |
| #751 | Mesh relay opt-in |
| #752 | Telemetry consent |
| #753 | Alarm acknowledgements (default `InMemoryAlarmStore`; no CLI wiring to `SqliteAlarmStore` found) |
| #754 | Routing takes `/routing/{video,audio,subtitle}/take` and `/commands/swap` |
| #755 | Device `/set-mode` requested mode |
| #756 | Source `/start` and `/stop` demand |
| #757 | Program output `/commands/start` and `/commands/stop` |
| #758 | API lease install `/licence/lease` |
| #759 | Media-player transport state |

Still unconfirmed (no subissue until traced): device-pattern state and salvo recall legs. Define whether active/on-air state is product intent before persisting it. Per-store restart tests exist only for stores noted as implemented elsewhere (e.g. #743); none is added here.
