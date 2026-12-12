# Runtime-intent restart protocol — design proposal (#744)

Status: **proposal, not implemented**. This note gives the thirteen #744
sub-issues (#747–#759) one shared protocol instead of thirteen independent
ones, so each fix is reviewed against the same contract and the same test
shape. It does not implement any sub-issue and changes no runtime code.

## Why one protocol, not thirteen ad hoc fixes

[`operator-state-restart-classification.md`](operator-state-restart-classification.md)
lists thirteen confirmed memory-only operator-intent stores. Each sub-issue
repeats the same five acceptance lines verbatim: durable write-before-apply,
validated restore, fail-closed, a restart test plus a storage-failure test,
and an explicit intent-vs-observation decision. Two durable precedents already
exist and agree on the shape without having coordinated on a shared name for
it:

* **Config-backed collections** (`docs/architecture/live-durable-desired-state.md`):
  write-through into `desired.json` via `boot_model::commit_resource`/
  `commit_desired*` before the store or the live engine changes; a failed
  write returns 5xx before any mutation; boot restores through validation and
  refuses a corrupt envelope outright.
* **API fill-refresh schedules** (`crates/multiview-control/src/fill_refresh.rs`,
  issue #472/#743): an atomic temp-write/fsync/rename into
  `<state dir>/fill-refresh.json` before the schedule takes effect; no state
  directory refuses the write outright (never memory-only); boot reinstalls
  every stored schedule due in its current slot; an after-rename sync failure
  is reported as *indeterminate*, not silently "saved".
* **API lease install** (issue #758, branch `ship/758/api-lease-durability`,
  commit `7459c2ac9`, **not yet merged to `main`** — this precedent is cited
  for its design shape only, not as completed work): validate without
  publishing, persist into the boot-watched lease directory
  (write-to-temp/fsync/rename), then apply; a storage failure or missing
  directory returns 503 and applies nothing.

All thirteen sub-issues (#747–#759) are open; none is implemented or merged
at the time of this proposal, including #758. Any later reference to one of
them as "done" must be re-verified against its actual merge state, not
assumed from this note.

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
above, which already satisfy the contract and need no change.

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

1. Validate the request against the full in-scope contract (shape,
   authorization, referenced-object existence) **before** any write — the
   existing per-route checks are unchanged.
2. Serialize the complete new record for that store (not a delta) with an
   explicit version tag (`store_version`, independent of the schema version —
   see Versioning below).
3. Write it durably before the operation is applied or acknowledged:
   temp-file-in-same-directory + `fsync` the file + atomic rename + `fsync`
   the containing directory (`boot_model::write_atomic_checked`'s
   `write_atomic_with_sync`, the same primitive `desired.json` and
   `fill_refresh.rs`'s **normal store write** already use for every ordinary
   create/update/replace of their main file).
4. The route applies the change to the live runtime state only once the
   write in step 3 is at least **visible** at its target path (the rename
   completed) — never before. Visibility has two outcomes, both defined in
   §3: a write that is visible *and* confirmed durable (directory fsync
   succeeded) applies and returns an ordinary success; a write that is
   visible but *not yet* confirmed durable (directory fsync failed) also
   applies — the file and the live state must never diverge — but returns
   the indeterminate outcome, not success. A write that never became visible
   at all (failed before the rename) never applies and never returns success
   or indeterminate; it is refused per §3. "Durable" in step 3 above
   therefore means "visible, with or without a confirmed fsync"; a fully
   unconfirmed, invisible write is refused, not applied.

**Do not use a no-replace rename (`RENAME_NOREPLACE`/`RENAME_EXCL`,
`fill_refresh.rs`'s `write_no_replace`/`rename_no_replace`) for the normal
store write.** That primitive exists in `fill_refresh.rs` only to *set aside
a corrupt store as untouchable evidence* (`set_aside`, `keep_evidence`) — it
is explicitly designed to fail if the destination already exists, which is
correct for preserving a quarantined file forever but wrong for a store whose
whole purpose is repeated replacement on every later accepted request.
`write_atomic_with_sync`'s plain `rename(2)` — replace whatever is at the
target path — is the write primitive for every live record in this protocol,
matching exactly what `desired.json` and `fill_refresh.rs`'s main store file
already do on every commit. The no-replace primitive is reserved for the one
case in §2 where a corrupt record must be preserved untouched rather than
overwritten.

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

* If the durable write in step (1.3) fails before the rename is visible
  (`Before`/"fails to write the temp file" in `AtomicWriteError` terms), the
  operation is refused: no store change, no live-state change, no "succeeded
  in memory" response. The route returns a problem response (409/503 as
  appropriate, matching the licence-lease precedent) naming the storage
  failure, not a generic 500.
* If the rename itself succeeds but the following directory `fsync` fails
  (`AtomicWriteError::AfterRename`), the new content is visible on disk but
  its durability is unconfirmed. Follow the fill-refresh precedent exactly:
  apply the change in memory (the file and the live state must not diverge),
  log at `error`, and report the outcome to the caller as **indeterminate**,
  never as a plain "saved" 200/202. The next successful write of the same
  store re-confirms durability.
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
  (#756), and licence `install_lease` (#758, read on its own unmerged branch).

For the first group, the durable write happens under the same
`IdempotencyKey` reservation `submit_accepted` already requires, so a retried
request with the same key cannot double-write or produce two conflicting
durable records — no new work needed beyond wiring the write into that
existing admission path.

For the second group, adding the durable write without first deciding
whether the route needs idempotency at all would be wrong: each of these six
sub-issues must explicitly decide, and state in its own PR, whether its route
(a) adds `IdempotencyKey` extraction the same way the first group already has
it, matching `submit_accepted`'s pattern, or (b) documents why a durable
replace-on-latest-intent write is safe without a request-level idempotency
key (for instance because the write itself is naturally idempotent — the same
accepted body always produces the same record, so a client-side retry
converges on one record regardless of request de-duplication). This proposal
does not assert idempotency-key coverage it has not verified, and does not
pre-decide which of (a)/(b) each of the six routes should choose.

* A later write to the same key (same store entry — e.g. the same tally
  override, the same device mode) **supersedes** the earlier one; the durable
  record always reflects the latest accepted intent, never an append-only log
  the restore path must replay and reconcile. This matches `fill_refresh.rs`'s
  `stored()`: "the latest intent of each (a staged replacement over the spec
  still running)".
* The HTTP acknowledgement (2xx) is only returned after the durable write
  commits (§1) — never before, and never from a handler that returns success
  optimistically while the write happens asynchronously afterward. An
  indeterminate write (§3) acknowledges with the indeterminate outcome
  encoded in the response body or a response header, not with a plain
  success.
* A duplicate-apply race (two requests racing the same key, a retry racing a
  restart) is resolved by the existing idempotency reservation plus the
  supersede rule: the durable store never ends up with two records for one
  key, and a restore reads exactly one record per key.

### 5. Store-only mode (no state directory configured)

Three existing precedents disagree on behavior with no state directory, and
this protocol picks the fill-refresh answer as the default for new stores:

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
* A store family that is naturally a single scalar (telemetry consent,
  mesh relay opt-in, program run/stop intent) does not need a keyed map; its
  adapter still owns one durable file plus the same write-before-apply and
  fail-closed call shape.
* **Synchronous-apply routes vs. bounded-async-mailbox routes — two adapter
  shapes, not one.** §1 step 4 assumes the route itself applies the change to
  live state before returning, the way `submit_accepted`'s callers (tally,
  device mode, switcher/keyer, routing takes, run/stop) enqueue a command and
  treat admission to the bus as the application boundary. That assumption
  does not hold for every one of the thirteen routes. Media-player transport
  (#759) is the clearest case: `media_players.rs`'s `load`/`cue`/`play`/
  `pause`/`stop`/`seek` submit into a **bounded, per-player, two-class
  transport mailbox** — state verbs conflated latest-wins, targeted load/
  cue/seek a bounded drop-oldest FIFO — that the player thread drains
  between frames, off the control-plane request entirely and with no
  synchronous apply acknowledgment back to the route. `submit_accepted`'s
  202 means "admitted to the bus," never "applied by the player." For such a
  route, §1 step 4's "apply the change... and return success" cannot mean
  "the player actually moved": it can only mean "the durable write
  committed and the command was admitted to the bus without being shed."
  Whether the player later actually reaches that state, and how a boot
  restore reconciles a durably accepted intent against whatever transport
  state the player thread independently recovers, is **not decided by this
  protocol** and is out of scope for this note; each sub-issue whose route
  has this bounded-mailbox shape (at minimum #759, and any other route
  found to share it) must design and document, in its own PR, an explicit
  per-route adapter contract covering: what "applied" means when admission
  and execution are decoupled; what happens to the durable record when the
  bus sheds the command after a successful write (the write already
  committed — does the record then describe an intent the engine never
  executed, and if so how is that surfaced to the next restore or to the
  operator); and how a restored durable intent is reconciled against
  independently-recovered engine-owned state (for #759 specifically, ADR-0057
  currently treats loaded asset, transport and position as engine-owned,
  non-persisted state — reconciling that boundary is this protocol's open
  question, not its answer). This note's write-before-apply/fail-closed/
  restore shape (§§1–3) still applies to the durable-write half of such a
  route; only the apply/acknowledgment half needs a route-specific decision
  this note does not make.

### 7. Storage failure tests

Every sub-issue's restart regression test (required by its own acceptance)
is paired with a storage-failure test using the same two injection points
`fill_refresh.rs`'s and `desired.json`'s own merged test suites already use: a
write failure *before* the rename becomes visible (temp-file create or write
fails) and a failure *after* the rename but during the directory `fsync`. The
first asserts the refusal: no store change, no live-state change, a typed
failure response. The second asserts the indeterminate-but-applied outcome:
the live state changed, the response says indeterminate, and the store
content is visible (matching §3). Reuse the existing injectable
`AtomicWriteError`-style seam (`fill_refresh.rs`'s `self.write` field being a
fault-injectable closure in tests) rather than inventing a new fault-injection
mechanism per store.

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
  giant PR. All thirteen, including #758, are open and unmerged as of this
  proposal (see "Why one protocol" above); a sub-issue's implementer may copy
  the write/restore skeleton from whichever sibling PR merges first, rather
  than re-deriving it from this note each time, but must re-check that
  sibling's actual merge state before citing it as a precedent.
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
  write-before-apply/fail-closed/restore shape (§§1–3) is unconditionally
  safe to use for the durable-write half of any of the thirteen routes. It
  does **not** by itself make any route's *application* safe, correct, or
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
