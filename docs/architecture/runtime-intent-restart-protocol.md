# Runtime-intent restart protocol — design proposal (#744)

Status: **proposal, not implemented or implementation guidance**. This note
identifies risks and candidate design constraints for the thirteen #744
sub-issues (#747–#759). It does not establish a safe protocol or make any
route safe to implement by copying this document. Each sub-issue requires its
own design review, route/bus audit, tests, and explicit acceptance of its
failure and recovery semantics. This document changes no runtime code.

## Why one protocol, not thirteen ad hoc fixes

[`operator-state-restart-classification.md`](operator-state-restart-classification.md)
lists thirteen confirmed memory-only operator-intent stores. Each sub-issue
repeats the same five acceptance lines verbatim: durable write-before-apply,
validated restore, fail-closed, a restart test plus a storage-failure test,
and an explicit intent-vs-observation decision. Two existing mechanisms are
relevant, but they are **not equivalent precedents** for this protocol:

* **Config-backed collections** (`docs/architecture/live-durable-desired-state.md`):
  `desired.json` is an existing persistence mechanism, but only a partial and
  unsafe counterexample for this protocol. `commit_desired` can return
  `CommitIndeterminate` (503) after rename, while its caller publishes the
  accepted state for that outcome. It therefore does not guarantee that a
  failing request precedes every mutation. Boot validates the envelope and
  refuses a corrupt one; that does not repair the post-rename acknowledgement
  gap.
* **API fill-refresh schedules** (`crates/multiview-control/src/fill_refresh.rs`,
  issue #472/#743): a separate mechanism writes atomically to
  `<state dir>/fill-refresh.json` before the schedule takes effect; no state
  directory refuses the write outright (never memory-only); boot reinstalls
  every stored schedule due in its current slot; an after-rename sync failure
  is reported as *indeterminate*, not silently "saved". Its guarantees and
  tradeoffs are specific to fill-refresh and are not asserted for config-backed
  collections or the protocol proposed here.
* **API lease install** (issue #758) is a separate signed-grant/license-install
  adapter. Its current implementation reports a post-rename directory-sync
  failure as `AppliedButUncertain`: it publishes the visible binding, returns
  HTTP 503, and requires a retry of the same binding to confirm durability. This
  endpoint-specific behavior is not evidence that the protocol proposed here is
  implemented or safe to copy. No atomic-replacement guarantees from this
  protocol transfer to it, and none of its guarantees transfer to this protocol.

The #758 adapter remains separate from this proposal. This note does not
establish that its design or implementation is a safe pattern for other stores.

None of the remaining thirteen stores (switcher PGM/PVW, keyer on-air, routing
takes, graphics playout, tally overrides, mesh relay, telemetry consent, alarm
acks, device mode, source demand, run/stop, media-player transport) has a
store family of its own the way config collections and fill schedules do.
Building thirteen one-off persistence formats would multiply review surface
and make the "restart test + storage-failure test" pattern inconsistent across
PRs. This note names one generic envelope and acknowledgement contract so each
sub-issue implementer adapts one record shape to one new struct and one new
restore call, instead of designing a store from nothing.

## Scope and boundary

In scope: the write-before-apply / validate-at-boot / fail-closed / ack
protocol shape, and how a domain plugs a store-specific record into it. Out of
scope: which stores are intent vs. observation (the classification doc already
decided that per issue); the actual Rust types, file layout, or wire format
for any one store (each sub-issue's implementer chooses those, following this
shape); UI/API surface changes; the config-collection and fill-refresh paths
above. The config-collection `desired.json` path is a **partial/unsafe precedent**,
not evidence that this protocol is satisfied: `BeforeRename` returns a repository
failure without publication, while `AfterRename` returns `CommitIndeterminate`
(503) after the replacement is visible. Its caller invokes
`model.set_accepted(desired)` on success and on that `AfterRename` outcome, but
not on `BeforeRename`. Thus the indeterminate failure can mutate accepted state;
the path does not fence and reconcile the visible
post-rename generation. Do not tell implementers that path meets this protocol
until it is reconciled. The fill-refresh path has separate semantics and is not
being certified here.

This note does not re-decide intent-vs-observation for the thirteen rows —
each sub-issue already carries that decision from the classification table.
It only standardizes *how* a confirmed-intent store is made durable.

Also out of scope, and **not resolved by this note**: the application-side
boundary for a route whose admission (durable write, bus submit) and apply
(a separate consumer thread actually changing state) are decoupled — see §6
and "Decoupled admission vs. apply" below. This affects at least #759
(media-player transport) and must be designed and reviewed per sub-issue,
not assumed solved by §§1–3's write/restore/fail-closed shape alone.

## Protocol shape

### 1. Durable write-before-apply

A mutating route that changes an intent store performs, in order:

1. Acquire the per-store transaction fence before any state-dependent
   validation. Validate the request against the full in-scope contract (shape,
   authorization, referenced-object existence) before any write.
2. Serialize the complete new record (not a delta) with an explicit version
   tag (`store_version`, independent of schema version — see Versioning).
3. Commit the complete record with the store's transaction/fencing mechanism.
   A per-store serialization fence must cover validation against current state,
   generation assignment, durable persistence, and publication. Do not release
   the fence between validation and commit. For a filesystem adapter, use a
   same-directory temp file, file `fsync`, atomic replacement, then directory
   `fsync`; track replacement visibility and crash durability separately.
4. Publish the committed generation to live state only after its commit point.
   A pre-replacement failure means no publish and a refused request. If
   replacement succeeds but directory `fsync` fails, the replacement is
   visible but durability is unconfirmed: return indeterminate, not success.
   Do not blindly roll back or allow a conflicting write. Keep the store fenced
   until the adapter reconciles visible data and publication.

**Do not use a no-replace rename (`RENAME_NOREPLACE`/`RENAME_EXCL`,
`fill_refresh.rs`'s `write_no_replace`/`rename_no_replace`) for the normal
store write.** That primitive exists in `fill_refresh.rs` only to *set aside
a corrupt store as untouchable evidence* (`set_aside`, `keep_evidence`) — it
is explicitly designed to fail if the destination already exists, which is
correct for preserving a quarantined file forever but wrong for a store whose
whole purpose is repeated replacement on every later accepted request.
`write_atomic_with_sync`'s plain `rename(2)` — replace whatever is at the
target path — is the write primitive for every live record in this protocol.
This is only a filesystem-mechanism comparison: `desired.json` and
`fill_refresh.rs`'s main store file also use replacement rename, but their
acknowledgement and recovery semantics are distinct and are not certified here.
The no-replace primitive is reserved for the one case in §2 where a corrupt
record must be preserved untouched rather than overwritten.

A store with natural per-key granularity (tally overrides, device modes,
source demand holds) may use one file per key or one keyed document per
store family; either is acceptable as long as step 3's atomicity covers one
complete record per write — a full replace of that one file's content, not a
delta — matching the "replace exactly that item" rule
`live-durable-desired-state.md` uses for config collections. A rename-based
write (replacing) is the only mechanism considered here for normal writes; no
sub-issue should invent UPDATE-in-place/truncate, and no sub-issue should
apply a no-replace rename to its live store file.

### 2. Validated restore at boot

Boot reads the store's durable record(s), the same way `boot_model` reads
`desired.json` and the fill-refresh scheduler reads `fill-refresh.json`:

* A record that fails schema validation, carries an unknown `store_version`,
  or is internally inconsistent (for example an alarm ack referencing an alarm
  id the current alarm catalog does not have) is **rejected and reported**,
  never partially applied and never silently coerced into a default. Rejection
  means: log at `error` with the path and the reason, keep the original bytes
  untouched (write a `.rejected` sibling the way `fill_refresh.rs` does for
  evidence, where the record set is a collection, not a single scalar), and
  either fail the specific sub-system's restore (continuing boot without that
  one store's recovered state) or fail the whole boot, decided per store by
  whether a partially-restored runtime is more dangerous than a store that
  starts blank. Record that choice explicitly in each sub-issue's PR
  description; do not leave it implicit.
* A missing record (first boot, or a store never written) restores to the
  documented default — not an error.
* A valid record restores exactly that state before the first client request
  is served from the affected endpoint, the same ordering `fill_refresh.rs`
  uses ("boot reinstalls every stored schedule due in its current slot"
  before scheduling begins) and `boot_model` uses for `desired.json` outranking
  `active.toml`.

### 3. Fail-closed on storage failure

* `AtomicWriteError::BeforeRename` means the replacement did not become
  visible. Refuse the request and do not publish it.
* `AtomicWriteError::AfterRename` means replacement became visible, but the
  directory `fsync` did not confirm crash durability. The outcome is
  indeterminate, not success. Do not assume a later write automatically
  resolves this condition. Keep the store fenced until the adapter reconciles
  the visible generation, pending idempotency result, and publication. Permit
  a new request only after reconciliation commits a known generation or
  restores known-good data without violating the domain contract.
* The #758 lease adapter uses separate, endpoint-specific handling: after
  rename, a directory-sync failure yields `AppliedButUncertain`, publishes the
  visible binding, and returns HTTP 503 for an identical retry. This does not
  establish the protocol proposed here or make the lease adapter a safe pattern
  for other stores. No atomic-replacement guarantees transfer between them.
* A corrupt *existing* store at boot never resets silently to defaults (see
  §2); a storage-unavailable condition at boot for a store that is required
  for safe operation stops that sub-system's restore with a logged error, not
  a silent empty start, mirroring `desired_migration`'s "corrupt `desired.json`
  stops startup with an error naming the file and the reason" rule. A store
  whose own classification says "fail-soft is acceptable" (none of the
  thirteen rows currently claims this) would need to say so explicitly and
  name its fallback.

### 4. Idempotency, supersede and acknowledgement

Route-by-route verification (static read of `origin/main`, this proposal's
own snapshot) shows the thirteen routes split into two groups, not one:

* **Already extracts `IdempotencyKey`**: switcher PGM/PVW/cut/auto
  (`submit_switcher`, #747), keyer verbs (`switcher_keyers::submit`, #748),
  tally `set_override`/`clear_override` (#750), routing `take_route` and
  `cmd_swap` (#754), device `set_mode` (#755), program `cmd_start`/`cmd_stop`
  (#757), and every media-player transport route (#759).
* **Does NOT currently extract `IdempotencyKey`**: graphics `cue`/`take`/
  `clear`/`next` (#749), mesh `set_relay` (#751), telemetry `set_consent`
  (#752), alarm `ack_alarm` (#753), source `start_source`/`stop_source`
  (#756), and licence `install_lease` (#758, whose endpoint-specific durable
  behavior is tracked separately).

An in-process `IdempotencyKey` reservation is not a durable idempotency
record. It may suppress a concurrent duplicate while the process lives, but
it cannot return the original result after restart or prevent a retry from
re-applying after restart. Do not claim restart deduplication from the
`submit_accepted` reservation or from replacing one latest-intent record.

Any route that promises retry deduplication MUST durably associate the key
(scoped to authenticated principal and operation) with a request fingerprint
and result state. Persist `Pending` before publishing an operation; persist
`Committed` with the replayable result after its commit point. A matching
retry returns the saved result without applying again; key reuse with a
different fingerprint is rejected. Define pending recovery explicitly:
resume safely, report indeterminate, or reconcile with a domain-specific
query; never silently treat pending as new. Document retention limits. The
intent record and idempotency result must share an atomic transaction or a
documented crash-recovery protocol.

Routes without `IdempotencyKey` extraction must decide whether to add it or
accept a weaker guarantee. Without a durable idempotency record, state that
only process-local duplicate suppression applies (if present), restart
deduplication is not provided, and retries may repeat an operation. Replacing
the latest-intent record may converge to one state for repeated bodies, but
does not prove one-time application or replay the original result. Never
present replacement as equivalent to durable request idempotency.

* A later write to the same store entry may supersede earlier intent only
  under the serialization fence (§6). The durable record holds the latest
  committed generation, not an append-only replay log.
* Return success only after the declared commit point. Return indeterminate
  if a commit may have happened but its outcome cannot be confirmed.
* Test concurrent same-key requests, different-body key conflicts, restart
  after `Pending`, restart after commit but before response delivery, and
  replay of a committed result. Also assert any weaker guarantee where a route
  offers no durable idempotency record.

### 5. Store-only mode (no state directory configured)

Existing precedents differ on behavior with no state directory. This proposal
suggests the fill-refresh refusal as a candidate default, not an established
safe implementation rule. Each store needs a reviewed failure contract:

* `fill_refresh.rs`: with no state directory, an **API** schedule write is
  refused outright ("fill refresh schedules cannot be saved on this server …
  declare the fill in `[[media_fill]]` instead"); config-declared fills still
  work because they don't need this store.
* `commit_resource_by` (`boot_model.rs:565`): is a **no-op** when no boot model
  is loaded — a softer failure mode than a refusal, and one the classification
  doc flags as a caveat, not a model to copy.

Each of these thirteen stores has no config-file alternative the way fills do
(an operator cannot "declare" a PGM/PVW selection in `[[media_fill]]`-style
config), so the no-op behavior is not available: there is no other channel for
the intent to reach the runtime durably. The default for new stores is
therefore: **refuse the mutating request with a typed problem response naming
the missing state directory**, exactly like `fill_refresh.rs`'s API-schedule
path, never a silent no-op and never a memory-only accept. A sub-issue that
believes its store should instead degrade to transient (accept and apply, warn
that it will not survive a restart) must justify that explicitly against
"operator intent" from the classification table — the default assumes it
should not, because the classification already confirmed intent, not
observation, for every one of these thirteen rows.

### 6. Domain adapter semantics

Each sub-issue adapts this shape through one seam rather than reimplementing
the write/restore/fail-closed machinery:

* **Record type**: a small, versioned `Serialize + Deserialize` struct per
  store (e.g. `StoredTallyOverride`, `StoredDeviceMode`), holding exactly the
  accepted intent fields plus `store_version`, mirroring `StoredFill`.
* **Store adapter**: one type per store family owning the durable path(s), a
  `persist(record) -> Result<Durability, Error>` call returning the
  tri-state (`Durable` / `Indeterminate` / refused via `Err`) used in §3, and
  a `restore() -> Result<Vec<Record>, RestoreError>` call used at boot,
  mirroring the shape of `fill_refresh.rs`'s internal `persist`/load pair
  (`self.write`, `self.durable`) without requiring a shared Rust trait across
  unrelated crates — a shared *shape*, not shared generic code, keeps each
  domain's file layout decoupled from the others' and avoids a forced
  abstraction over genuinely different record shapes (keyed maps vs. single
  scalars vs. per-object small records).
* **Wiring point**: the restore call runs from the same boot phase
  `boot_model::restore_accepted_stores` and the fill-refresh "reinstall due
  schedules" call already run from, before the HTTP listener starts accepting
  the affected routes' traffic, so no request can observe a restored object as
  absent during the restore window.
* **Per-store transaction fence and generation.** Serialize concurrent writes
  to one store family across validation, state-dependent checks, generation
  allocation, durable replacement, and publication. Atomic rename alone does
  not prevent lost updates: handlers can validate against the same old value
  and publish out of order. Allocate a monotonically increasing generation
  under the fence; include it in the record and publication. Consumers must
  reject stale generations. Async commands carry their generation, and each
  consumer ignores any command older than its latest accepted generation.
  Define generation recovery at startup and overflow behavior. Use a separate
  fence for each store family; unrelated stores do not share a transaction.
* A store family that is naturally a single scalar (telemetry consent,
  mesh relay opt-in, program run/stop intent) does not need a keyed map; its
  adapter still owns one durable file plus the same write-before-apply and
  fail-closed call shape.
* **Asynchronous consumers and command-bus capacity — every route needs an
  explicit contract.** A successful durable write followed by a failed or
  shed bus submission is not a successful operation and must not produce a
  plain 2xx. Classify every route and each downstream bus/queue: state its
  capacity and overflow policy, whether submit can fail after persistence,
  and whether the route can roll back, retain a pending intent for retry, or
  must return indeterminate. Cover switcher, keyer, routing, graphics, tally,
  mesh, telemetry, alarm, device, source, run/stop, media-player, and lease
  install routes. Do not audit only the media-player mailbox. A route may
  acknowledge admission only after the bounded bus accepts the command, and
  must state that admission is not execution.

  Media-player transport (#759) shows the risk: `media_players.rs` submits
  load/cue/play/pause/stop/seek into a bounded per-player, two-class mailbox
  drained between frames, with no synchronous apply acknowledgment. State
  verbs use conflated latest-wins behavior; targeted load/cue/seek use a
  bounded drop-oldest FIFO. This describes one route only; it does not prove
  the behavior or capacity of other buses. A durable record may remain after
  submit rejection and then describe unexecuted intent. The route must surface
  that condition and reconcile it on retry or restore. ADR-0057 treats loaded
  asset, transport, and position as engine-owned state. This proposal does not
  resolve that boundary or make any route implementation safe by itself.

### 7. Storage failure tests

Every sub-issue must test restart recovery and each route must test its store
fence, generation ordering, and downstream bus result. Inject failures before
replacement and after replacement but before directory `fsync`. The first
case must refuse without publication. The second must return indeterminate
and exercise reconciliation; do not assert safe publication merely because
the file is visible. Also test bus rejection after persistence, queue overflow,
and retry/recovery for each route's actual capacity and overflow policy. Test
concurrent updates that validate against the same old state and prove that
generations publish in order. Where a route offers durable idempotency, test
concurrent retries and restart recovery for `Pending` and `Committed` results.
Use a fault-injection seam appropriate to each store; do not assume one
existing closure fits all.

### 8. Versioning and migration

* Every durable record (and section of a keyed store) carries an explicit
  integer `store_version`, independent of the HTTP API version and the config
  schema version, exactly as `fill_refresh.rs`'s `STORE_VERSION` constant and
  `desired.json`'s envelope version already do.
* An unknown (future) `store_version` at restore is rejected per §2, never
  guessed at or coerced — this protects a rollback to an older binary from
  misreading a newer record.
* A version bump that changes a record's shape ships its own forward
  migration function, read-tested against a fixture of the previous version,
  the same way `desired_migration`/first-boot migration is tested against a
  legacy `active.toml` fixture. Migration runs at restore time, not at write
  time, so an old binary that never restores a newer-version record is
  unaffected.
* No sub-issue should widen this protocol's surface by inventing its own
  cross-store migration mechanism; each store's migration is local to its own
  record type.

### 9. Safe rollout

* Each of the thirteen sub-issues ships independently, as its own PR with its
  own restart test and storage-failure test — this note does not ask for one
  giant PR. Implementers should follow this protocol and validate any sibling
  implementation independently; do not assume that sibling code is a safe
  precedent or that guarantees transfer between adapters.
* Rollout order follows the classification doc's existing ranking (operator
  impact): on-air/live state first (#747, #748, #754), then playout and
  overrides (#749, #750), then opt-in/consent/ack stores (#751, #752, #753),
  then device/source/run intents (#755, #756, #757), then media-player
  transport (#759) and the lease install path (#758) — this is the same
  order the classification doc proposed and this note does not reorder it.
* A sub-issue that discovers this shape does not fit its store (for example a
  store whose "latest wins" supersede rule is unsafe for its domain) stops and
  documents the mismatch in its own PR rather than silently diverging from
  this note; it does not block the other twelve.
* No sub-issue in this list touches the output-clock data plane (invariant
  #1) or awaits a client from the engine (invariant #10): every write and
  every restore happens on the control plane, matching `live-durable-
  desired-state.md`'s "all serialization, validation and disk writes run on
  the control plane; file I/O uses `spawn_blocking`" rule, which this note
  adopts unchanged for the thirteen remaining stores.
* Deployment is out of scope for this note: it proposes a shared design only
  and is not a request to deploy any change.

## Uncertainty and open questions for sub-issue implementers

* **Multi-record stores vs. single-file stores.** Tally overrides and device
  modes are naturally keyed (one record per tally/device); telemetry consent,
  mesh relay opt-in, and program run/stop are naturally scalar. This note
  allows either shape under the same write-before-apply contract, but does
  not mandate one file layout — each sub-issue should state its choice and
  why in its own PR.
* **Boot-order interaction with the engine.** Several of these stores
  (keyer on-air/arm, PGM/PVW, routing takes) interact with live engine state
  that itself has its own boot-time initialization (e.g. `patch.rs::
  persist_relay`, `output_routing.rs`). This note assumes restore happens
  before the engine starts accepting the corresponding live commands, the
  same way `boot_model::restore_accepted_stores` runs before the listener
  starts, but each sub-issue must verify against its own engine wiring that no
  ordering hazard exists (for example restoring a keyer "on-air" flag before
  the keyer's definition itself is loaded).
* **Fail-closed boundary for boot-time restore failures.** §2 says each store
  decides per-store whether a corrupt record should stop only that
  sub-system's restore or the whole boot. This note recommends the narrower
  (sub-system-only) failure for the lower-impact stores (#750–#753, #755,
  #756) and the full-boot failure for stores that gate "never off-air"
  behavior (#747, #748, #754, #757), matching the classification doc's
  impact ranking, but defers the final call to each sub-issue's reviewer.
* **Whether run/stop intent (#757) needs a third state.** `cmd_start`/
  `cmd_stop` currently only submit a command; this note assumes the durable
  record is a simple last-accepted-intent (`Running` / `Stopped`), but #757's
  own classification row notes "boot run-state after a stop was not traced" —
  its implementer should confirm there is no needed third state (e.g.
  "stopped due to a fault" vs. "stopped by the operator") before committing
  to the two-state record.
* **Decoupled admission vs. apply (§6, most acute for #759).** This note's
  write/restore shape (§§1–3) does not by itself make even the durable-write
  half safe for any route. Per-store transaction fencing, generation
  publication, bus outcomes, and durable idempotency are required where
  applicable. It does **not** by itself make any route's *application* safe,
  correct, or
  even well-defined when admission (the durable write, the bus submit) and
  apply (the player thread, or any other off-request consumer, actually
  changing state) are decoupled, as they are for media-player transport
  (#759): the route enqueues into a bounded, frame-cadence-drained mailbox
  with no synchronous apply acknowledgment, and ADR-0057 currently treats
  the player's loaded asset, transport mode and position as engine-owned
  state this protocol does not reconcile. Resolving that reconciliation —
  what "applied" means, what a shed-after-write record means, how a
  restored intent meets independently-recovered engine state, and what
  restart-time seek/position semantics are correct — is **explicitly left
  to #759's own design and review**, not decided or expanded here. This
  note's contribution to #759 is limited to the durable-write/restore/
  fail-closed shape of §§1–3 and the adapter-shape question named in §6; it
  is not sufficient on its own for a safe #759 implementation, and must not
  be read as resolving #759's admission/apply boundary.

This note makes no implementation claim; it is reviewed and revised before any
of the thirteen sub-issues cites it as settled.
