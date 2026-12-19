# Private authority scenario runner

This tool is an experimental HTTPS authority + CPU decoder observer. It does not enable paid delivery or production routes. Its media transport is the local MoQ model plus IPv6 TCP, not QUIC or a device renderer.

```
CARGO_BUILD_JOBS=1 CARGO_INCREMENTAL=0 cargo run --locked \
  --manifest-path tools/native-exchange-runtime/Cargo.toml -- \
  --bootstrap /PRIVATE/manifest.json --marker /PRIVATE/engine-bookings.json \
  --expected /PRIVATE/expected-fresh.json --scenario release
```

Use `withdraw` or `exhaustion` for the other scenarios. Each invocation requires a fresh manifest/session and fresh output paths. Do not launch against the remote harness before captain review, the private 0600 manifest, and the approved SSH forward.

The process generates real HEVC and five AAC streams with FFmpeg. It acquires its own publisher lease, books two receivers, mints the mapping, writes the marker, and waits at most 120 seconds for the independent expected fragment. The reusable bootstrap renews during this handoff and extends the bookings. Credentials and roots are not logged.

The native phase reads the actual current-root DTO, checks its crypto IDs, creates `Publisher::from_authority` with a monotonic lease fence, and accepts signed grants against all six independently supplied raw IDs. Each receiver persists replay and sticky denial state. CPU decoder timestamps produce intervals, which pass through `record_decoded` and `ReceiptSpool::record_and_queue` before HTTP. Only the matching sequence acknowledgement removes an exact queued receipt. The engine does not debit a balance.

Release and exhaustion deny receiver A while receiver B continues. Story withdrawal denies both receivers. `Flush` clears bounded encoded, decoded, presentation and audio observer queues; this is not proof of device callbacks.

### Receipt and extension ordering (#205)

Web reports **remaining** escrow, not the original reservation. A receipt can observe a concurrent extension even if its POST began earlier. The proof therefore serializes receipts and funding extensions per booking from before HTTP through durable acknowledgement. A pending renewal takes priority over further receipts; gate admission fails closed after four seconds (one three-second transport timeout plus local persistence margin). Funded A's expected refusal never adds escrow and runs independently, even during receipt HTTP. Neither the other booking nor the grant, lease or watchdog workers take that gate. No receiver lock spans either HTTP request.

Fresh bookings start at zero charged and `reserved_micro` equal to the rounded cumulative price at `rate_micro_per_minute`. Before media, bind the validated booking and lease generation to this balance, including any confirmed handoff extensions. Only a fresh 201 for the same booking, exact duration and expiry step may increase escrow. Verify `addedReservedMicro` against the difference of rounded cumulative prices and `reservedMicro` against the previous remaining amount plus that increment. Persist the new balance in RS05 before publishing the extended window. A replay 200 is not funding.

Only the oldest exact pending receipt may be sent. Its acknowledged total must advance by the reported delta and the total plus remaining escrow must stay constant. An old receipt replay can carry its original delta alongside current totals; never apply it to a different pending item. Reopening checks the durable balance instead of resetting it. An unconfirmed extension, conflicting snapshot or storage failure stops the proof; this is not automated crash recovery or settlement. Release/expiry retain escrow until separate finalisation, outside this proof.

## Funded expiry (`credit-cutoff`)

The optional `scenario.fixtureProfile.name` is `funded-expiry`. This contract matches Web v0.89.10 (`1975b321efb3c86ff54fff662947a4530dbcd34b`), whose fixture blob `d3088c2bd0ca4c59e415205265b9452fbda1ce47` matches the reviewed candidate. Missing profile or `standard` preserves the existing request bodies and extension cadence. Funded defaults: rate 600000 micro/minute, A duration 10000ms, extra 5000ms, extension due 3000ms after booking, status 409, cause `insufficient_credit`, detail containing `prepaid exchange balance cannot cover`. Funded windows must be at least 5000ms, and the total booking plus extension window must not exceed 60000ms. A's wallet must equal `ceil(rate * bookingDurationMs / 60000)`; B must fund at least its own 60000ms window. Supply both balances as decimal strings. The native offline scenarios use A's exact computed reserve for their 30000ms and 5000ms profiles and fund B with `600000`. B always books 60000ms and retains its normal 201 extension worker. No credentials belong in this block.

Focused checks:

```sh
cargo test --locked --manifest-path tools/media-crypto/Cargo.toml --test harness_bootstrap
cargo test --locked --manifest-path tools/native-exchange-runtime/Cargo.toml --test authority_scenario credit_cutoff_uses_early_credit_refusal_and_paid_boundary -- --test-threads=1
```

Connected command (controlled harness only):

```sh
cargo run --locked --manifest-path tools/native-exchange-runtime/Cargo.toml -- --bootstrap /PRIVATE/manifest.json --marker /PRIVATE/engine-bookings.json --expected /PRIVATE/expected-fresh.json --scenario credit-cutoff
```

The paid boundary is the booking 201 row's `expires_at` (snake_case JSON integer, Unix ms; `created_at + durationMs` is checked). If the expected-fresh fragment arrives with less than 2000ms remaining, the run fails with an explicit message instead of fabricating media. The offline `late-fragment` scenario uses the minimum valid 5000ms window and holds the fragment until after expiry; it checks the failure guard. On success it prints one measured, non-secret line: A's `expires_at`, the 409 refusal instant, the observed cutoff instant and accepted receipt counts.

A's one-shot extension replaces its normal worker, including during the expected-fragment handoff. Only a timely 409 problem body with the credit-specific detail succeeds; expired or wrong-cause 409 fails closed. The engine never checks D1: the web captain independently verifies the unchanged expiry/reservation row. Grant expiry independently gates decode callbacks and the watchdog flushes queues. Actual decoded timestamps supply receipts; no future media is invented. At the paid boundary the runner requires the existing grant route to return 404, denies A durably, and proves B continues. It does not require `reservation_exhausted`. Finalize is intentionally omitted: the captain may verify the released settle/finalize path after the **real** expiry + 15000ms deadline, including replay refund zero. No endpoint, query parameter, or stop reason is added.

## Local evidence

`cargo test --manifest-path tools/native-exchange-runtime/Cargo.toml --test authority_scenario -- --test-threads=1` invokes the complete binary against a synthetic authority over real TLS in all three scenarios. It does not merely parse arguments. The mock independently supplies identities and signs binary MG02 grants. Native all-target clippy passes with `-D warnings`.

### Read the synthetic CI evidence (#205)

In the **native exchange client** job, read the summary only for a successful
run at the commit under review. The release and credit-cutoff results come
from separate executions of the real native CLI against a **local mock**.
The release result is a pass marker, not a latency sample. For credit cutoff:

- The refusal lead is the time from the credit-specific 409 to A's expiry.
- The observation delay is the time from expiry to the sample **after** the
  expired-grant check and **before** durable denial and queue verification.
  It includes polling and the authority round trip. It does not measure the
  last displayed frame, the queue flush duration, or an operator Stop.
- Accepted receipt counts are not decoded frame counts or charges. B must
  advance on all six tracks after the expiry check. The CLI must also verify
  A's empty queue and its six-track evidence before the test can pass.

To reproduce, set `CONSPECT_EXCHANGE_EVIDENCE_DIR` to a fresh, empty private
directory for the serial test command above. Read `release.txt` and
`credit-cutoff.txt` only after a zero exit. Never reuse a directory across
runs. Without this variable, the tests do not export files. The job does not
upload the CLI, fixture inputs, or captured process streams.

This is not proof against the Web authority, a physical decoder, or MoQ/QUIC.
It does not authorize billing or establish a restream worker lifecycle (#211).

## Review concerns / not yet live-ready

- No remote harness call has occurred. The captain must confirm the root/receipt contract and supply private files and forwarding.
- The contributor org raw identity comes from the authenticated root DTO, not from the expected fragment (which has no contributor field). All six MG02 identities are independently pinned.
- A bounded native coordinator uses one dedicated lease worker, two booking-extension workers, two grant workers, and one watchdog. Lease renewal starts on a one-second monotonic cadence; the transport timeout is three seconds. For standard A/B and funded B, the worker requests 20 more seconds no earlier than 21 seconds after the last successful booking or extension response. This leaves one second of margin under the authority's 60-second remaining-duration limit. Late workers do not issue catch-up bursts. The worker fails closed if the next due time cannot precede expiry. Funded A retains its separate booking-relative refusal timer. A lease or extension failure closes the shared fence without reacquisition.
- Initial booking HTTP 201 uses `expires_at`. A fresh extension HTTP 201 uses top-level `expiresAt` (safe integer Unix milliseconds). The worker does not accept a replay HTTP 200 as a fresh extension.
- The 10ms watchdog flushes receiver queues without a decoder callback. Decode and receipt HTTP do not hold receiver locks. Ordinary grant expiry suspends presentation; only a verified current grant resumes it. Authority denial remains durable and sticky. These changed expiry semantics require fresh security review.
- Local tests use a 35-second delayed native FFmpeg invocation to observe actual TLS renewals within five seconds, booking extension, and denial flush before decoder completion. The delayed command must fail closed on its stale result; this is not a successful long-running media-delivery claim.
- The local exhaustion mock supplies `reservation_exhausted` after actual decode evidence. It does not prove the remote fixture's real funding/rate threshold.
- Near-boundary grant retry is bounded but needs adversarial epoch-transition review. No live readiness is claimed solely from compilation or these local tests.
