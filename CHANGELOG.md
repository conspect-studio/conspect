# Changelog

All notable changes to **Conspect** — Rust software for live-media production, routing and
monitoring — are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

> **Status:** pre-release scaffold. Until the first tagged `0.1.0`, everything lives under
> [Unreleased] and the public API is considered unstable.

---

## [Unreleased]

The repository has been bootstrapped: the canonical conventions, the full design-research
corpus, the Architecture Decision Records, and the workspace skeleton are in place. No runtime
functionality ships yet — this is the documentation-and-scaffolding foundation that the
implementation will build against.

### Fixed

- **A source bound at startup no longer runs two audio connections (#691).** The
  demand manager adopted boot rails before the program bus existed, so it started
  a second audio rail; the first fed a store nothing read, wedged, and reopened
  the origin about every 50 s.

### Changed

- **Conspect Source-Available Non-Commercial License, Version 2.0** now governs
  copies supplied under those terms. Free use is personal, home, hobby and learning
  use plus the named non-monetized exceptions; creators must have fewer than 55,000
  aggregate audience members. Religious use and monetized Conspect content require
  paid licensing, including sponsorships and promotional gifts. Free use excludes
  paid/metered features and has no warranty, subject to statutory rights. Source
  study and authorized-use copies do not grant general modification, reproduction
  or redistribution rights. See [`LICENSE`](LICENSE).
- **Historical Version 1.0 relicensing event:** the project, then named Multiview,
  moved from `MIT OR Apache-2.0` to the Multiview Source-Available Non-Commercial
  License (© Aperim Pty Ltd). That event's broader grants are not the current policy
  for Version 2.0 copies. Earlier valid grants remain subject to their original terms.
  Third-party rights remain intact; enabling GPL codecs does not relicense Conspect.

### Added

- **The site and MoQ over HTTP/3 on the front door's UDP port (front-door slice 2, #288)**:
  with `[network] https_port`, the QUIC lane of the shared UDP socket is served by the new
  `multiview-h3` endpoint: every site and API request answers over HTTP/3 through the same router
  as the TCP door, and MoQ is a WebTransport session under `/moq/` on the same endpoint (single-use
  ticket checked before the session, `401`/`429` otherwise). 0-RTT is off. The TCP door advertises
  it with `alt-svc: h3=":<https_port>"; ma=86400` once the endpoint is up; `[network] alt_svc =
  false` turns the advertisement off when UDP is known unreachable. With `[network.tls]` the
  endpoint starts only once the certificate is serving. `MULTIVIEW_MOQ_ENDPOINT` must now point
  under `/moq` (`https://<host>/moq`; a bare host is normalised with a warning). Runbook:
  `docs/runbooks/front-door-cutover.md` ("HTTP/3 and Alt-Svc").
- **The engine serves TCP 443, TCP 80 and UDP 443 itself; nginx is no longer needed (front-door
  slice 6, #292)**: systemd socket activation (`deploy/systemd/conspect.socket`: TCP 443, TCP 80
  and a `ReusePort=yes` UDP 443 pair, so validated-flow steering survives) keeps the sockets
  open across engine restarts; without it the engine binds them itself. HLS delivery now
  matches the nginx static contract (`ETag`/`Last-Modified`, `304`, `If-Range`, 64 KiB bounded
  chunks, one blocking-pool hop per request); the embedded UI gets strong `ETag`s, `304`, gzip
  and a `404` for a stale hashed chunk. New keys: `[network] cert_file`/`key_file` (the door's
  own static certificate), `[network] acme_webroot` (HTTP-01 for certbot on port 80) and
  `[control] ui_dir` (serve a UI build from disk). `[control.tls]` static certificates reload
  without a restart. `scripts/hls-ttfb.py` measures segment TTFB against the nginx path; the
  mda001 cutover and rollback are in `docs/runbooks/front-door-cutover.md`.
- **Numbered mixer inputs and the mixer patch (patch panel, slice A).** An M/E may declare
  `[[switcher.mix_effects.inputs]] { number, label, video = { source } }` with `program_input` /
  `preview_input`; PGM/PVW then select input numbers and a CUT swaps inputs. The Switcher page
  shows the input bank with tally and a per-input re-patch. `GET /api/v1/patch` reads the
  engine's live table; `POST /api/v1/patch/plan|take` re-patch up to 64 inputs atomically on one
  tick (Idempotency-Key, 202, outcome on `switcher.operation`). Re-patching the input on Program
  is refused (`on-air-protected`) unless `on_air = "allow"`, and always during an AUTO on it. An
  applied patch is persisted into the accepted state. `select_program`/`select_preview` accept
  `input`. Without inputs, behaviour is unchanged (#341, ADR-0110).

- **Front-door certificates: setup, boot wiring and `multiview tls` (ACME, slice 5)**:
  `network.public_host` + `[network.tls]` now start the ACME service at boot. While it waits for a
  certificate, the front door serves a self-generated bootstrap certificate and stays in setup
  (fingerprint and a one-time setup code in the log). In setup it serves only the setup page and
  `/api/v1/tls/*`; everything else is a `503 /problems/tls-setup-required`. QUIC/MoQ on the
  front door starts once the certificate is installed, and renewals apply without a restart.
  Failing renewals raise the `tls-certificate` health warning. On the host, `multiview tls status`,
  `setup-code`, `set-credential` (value from stdin only, stored 0600) and `issue` give full
  recovery without a browser. The `acme` feature is now in the shipped presets; a `[network.tls]`
  config in a build without it refuses to start. Runbook: `docs/runbooks/acme-certificates.md` (#291).
- **The TCP 443 door serves the ACME certificate (slices 4 + 5)**: with `network.mode` and
  `[network.tls]`, the engine's TCP door serves the bootstrap, then the issued certificate (renewals
  on the next handshake), answers TLS-ALPN-01 (ALPN `acme-tls/1`) and gates every route behind the
  setup state; `[network.tls]` wins over `[control.tls]` for the door. Behind a proxy, setup-code
  limits key on the PROXY v2 client address and `multiview tls status` shows the TLS-ALPN-01 hint
  (#291).
- **ACME certificate engine for the network front door**: the
  `acme` feature of `multiview-control` issues and renews the front-door certificate over
  DNS-01 (Cloudflare token or global key) or TLS-ALPN-01 from Let's Encrypt, Google or a custom
  directory, with SSRF-screened egress, a private 0700 state directory, crash-safe TXT cleanup,
  ARI renewal and expiry alarms, on its own thread and runtime away from the output clock. New
  `[network.tls] allow_private_directory` gates a private custom directory. Tested against Pebble
  in the new `acme-pebble` CI job (#291).

- **Network front door: QUIC Retry, config wiring, capability + metrics, nft floor (ADR-0107
  slice 3, issue #289).** `network.quic.retry_above_handshakes` sends a QUIC Retry (RFC 9000
  §8.1.2) once that many handshakes are in flight, forcing an address-validation round trip before
  the vendored `MoQ` server spends a handshake slot; `[network.udp]`/`[network.quic]` expose every
  slice-3 limit (receive buffer, new-flow/STUN rates, validated-flow steering, retry threshold,
  connection cap) as config, all optional with the existing crate defaults. `GET
  /api/v1/system/capabilities` gains a `network` capability (steering mode, receive-buffer report,
  kernel-drop support, the nft UDP-443 floor as read at startup; unscoped keys only); `GET /api/v1/metrics/frontdoor`
  reports the live counters, steering gauges, the live nft-floor status and the QUIC retry count.
  Deploy artefacts: `deploy/nftables/conspect-udp443-floor.nft` (a two-tier per-source/per-/64 floor
  on UDP 443: new flows 2000/s, established flows 25 000/s, each packet charged to exactly one
  tier, no unmetered established exemption, and a full per-source set fails closed for UDP 443
  only; behaviour test `deploy/nftables/test-floor.sh`), the drop-in
  `deploy/systemd/conspect.service.d/20-nft-floor.conf` for slice 6's `conspect.service` (its root
  `ExecStartPre=+` writes the
  floor status to the root-owned `/run/conspect-floor/nft-floor.json`, which the engine trusts only
  as a root-owned, non-symlink, not group/other-writable file, as a report, never for enforcement),
  `deploy/sysctl/90-conspect-udp.conf`, and `docs/runbooks/udp-443-flood.md`.

- **Event journal.** Every raw SCTE-35, timed ID3 and HLS cue observation is recorded off-clock
  with its full decode, predicted wall-clock and on-air times, per source and day, with bounded
  retention (`[events]`). Read it in the Events dialog's Journal tab, or through
  `GET /api/v1/inputs/{id}/events/journal` and `.../journal.jsonl`. The Events panel now shows
  decoded markers with times, and the source's embedded clock instead of ID3 timestamp rows.

#### Repository scaffold
- Initial repository structure following the canonical [repository layout][layout]:
  `crates/`, `web/`, `docs/`, `examples/`, `deploy/`, `xtask/`, and `.github/workflows/`.
- Dual licensing under **MIT OR Apache-2.0** (`LICENSE-MIT`, `LICENSE-APACHE`).
- Toolchain pin via `rust-toolchain.toml` (Rust **edition 2021**, stable channel).
- Baseline tooling configs: `rustfmt.toml`, `.editorconfig` (with `clippy.toml` and
  `deny.toml` to follow as the workspace is wired up).

#### Architecture & conventions
- **[Canonical conventions][conventions]** — the single source of truth pinning project
  identity, repository layout, the crate map, the feature-flag taxonomy, the load-bearing
  technical invariants, the API/realtime conventions, the licensing model, and frontend +
  naming/style rules.

#### Research / design briefs
The verification-hardened deep briefs that back the implementation
(see the [research index][research]):

| Area | Brief |
|------|-------|
| Core Engine | [core-engine.md][b-core] |
| Resilience & A/V | [resilience-and-av.md][b-resilience] |
| Efficiency | [efficiency.md][b-efficiency] |
| Color | [color-management.md][b-color] |
| Streaming / Timing | [streaming-gotchas.md][b-streaming] |
| Preview | [preview-subsystem.md][b-preview] |
| Realtime API | [realtime-api.md][b-realtime] |
| Management | [management-capability-matrix.md][b-mgmt] |
| Web / API Stack | [web-api-stack.md][b-web] |

- Supporting reference material: a [bibliography][bib] and an
  [example-streams catalogue][streams].

#### Architecture Decision Records
- **89 ADRs** (status: *Proposed*) derived from the design briefs — see the
  [ADR index][adr]. Grouped by area:
  - Core Engine — `ADR-0001`…`ADR-0014`
  - Resilience & A/V — `ADR-R001`…`ADR-R009`
  - Efficiency — `ADR-E001`…`ADR-E009`
  - Color — `ADR-C001`…`ADR-C006`
  - Streaming / Timing — `ADR-T001`…`ADR-T008`
  - Preview — `ADR-P001`…`ADR-P005`
  - Realtime API — `ADR-RT001`…`ADR-RT006`
  - Management — `ADR-M001`…`ADR-M007`
  - Web / API Stack — `ADR-W001`…`ADR-W008`

  Load-bearing examples: the continuous-output guarantee ([ADR-R001][adr-r001]), the
  single internal timeline + fixed-cadence output clock ([ADR-T001][adr-t001]), the
  LGPL-clean default build ([ADR-0012][adr-0012]), and the axum web framework choice
  ([ADR-W001][adr-w001]).

#### Crate workspace skeleton
- Cargo workspace skeleton enumerating the canonical [crate map][cratemap]. All crates are
  prefixed `multiview-` and live under `crates/`; hardware/FFI/GPU code sits behind
  **off-by-default** Cargo features so the default `cargo check` builds the pure-Rust,
  LGPL-clean trait/type layer:

  | Crate | Responsibility |
  |-------|----------------|
  | `multiview-core` | Shared types & traits (`Frame`, `PixelFormat`, `ColorInfo`, `MediaTime`, stage traits). No FFI. |
  | `multiview-hal` | Hardware capability detection, backend registry, negotiation + cost model/planner. |
  | `multiview-ffmpeg` | Safe RAII wrappers over libav* (demux/decode/encode, hwframe lifecycle). |
  | `multiview-compositor` | Custom GPU compositor (scale + place + color convert + linear-light blend + overlay). |
  | `multiview-framestore` | Per-tile last-good-frame stores + tile state machine. |
  | `multiview-audio` | Per-input audio decode/resample/mix/route + EBU R128 metering. |
  | `multiview-overlay` | Overlay layers, text rendering, subtitle ingest/render. |
  | `multiview-input` | Ingest sources, input pacer, jitter buffers, timestamp normalization, reconnect. |
  | `multiview-output` | Output sinks/servers; encode-once-mux-many fan-out. |
  | `multiview-engine` | Protected output core: output clock, compositor drive, supervisor, hot-reconfig. |
  | `multiview-config` | Config & template schema, validation, config-as-code import/export. |
  | `multiview-events` | Shared realtime event types + versioned envelope. |
  | `multiview-control` | axum REST + WebSocket + SSE API, OpenAPI, auth, SQLite, embedded SPA. |
  | `multiview-preview` | Preview taps, preview encoder pool, WHEP/MJPEG/snapshot endpoints. |
  | `multiview-telemetry` | `tracing` + Prometheus metrics + health (`/livez`, `/readyz`). |
  | `multiview-cli` | Binary **`multiview`**: wires engine + control plane; run/validate subcommands. |
  | `xtask` | Dev automation (build web, gen OpenAPI/AsyncAPI, lint). |

  **Dependency direction:** `core` ← everything; `engine` depends on the media crates;
  `control`/`preview` depend on `engine` + `events`; `cli` depends on all. No cycles.

### Notes

- **Platforms:** Linux (x86_64 + aarch64) and macOS (Apple Silicon + Intel). **No Windows.**
- **Default dependencies are LGPL-clean; this is not a Conspect redistribution grant.**
  The opt-in `gpl-codecs` feature adds GPL dependencies and combined-work obligations,
  not permission to relicense or distribute Conspect. The proprietary `ndi` feature
  is off by default and runtime-loaded (never vendored). See the [licensing model][conventions].

---

## Versioning policy

Conspect follows **[Semantic Versioning 2.0.0](https://semver.org/spec/v2.0.0.html)**
(`MAJOR.MINOR.PATCH`):

- **MAJOR** — incompatible API changes (Rust public API across crates, and the
  REST/WebSocket surface under `/api/v1`).
- **MINOR** — backwards-compatible functionality.
- **PATCH** — backwards-compatible bug fixes.

Additional rules for this project:

- **Pre-1.0 (`0.y.z`):** the API is unstable; **minor** bumps may carry breaking changes,
  per the SemVer pre-release allowance. Pin exact versions if you depend on the crates.
- **Cargo feature flags are part of the contract.** Removing or repurposing a feature
  (e.g. `cuda`, `vaapi`, `ndi`, `gpl-codecs`, `webrtc`) is a breaking change.
- **REST/WebSocket API** versioning is independent of the crate versions and is carried in
  the `/api/v1` path and the realtime envelope version; bumping it is a breaking change.
- ADR status transitions (Proposed → Accepted/Superseded) are recorded in the ADRs
  themselves, not as version bumps.

---

[Unreleased]: https://github.com/conspect-studio/conspect/compare/HEAD

<!-- Architecture & docs -->
[conventions]: docs/architecture/conventions.md
[layout]: docs/architecture/conventions.md#2-repository-layout
[cratemap]: docs/architecture/conventions.md#3-canonical-crate-map
[research]: docs/research/README.md
[adr]: docs/decisions/README.md
[bib]: docs/reference/bibliography.md
[streams]: docs/reference/example-streams.md

<!-- Research briefs -->
[b-core]: docs/research/core-engine.md
[b-resilience]: docs/research/resilience-and-av.md
[b-efficiency]: docs/research/efficiency.md
[b-color]: docs/research/color-management.md
[b-streaming]: docs/research/streaming-gotchas.md
[b-preview]: docs/research/preview-subsystem.md
[b-realtime]: docs/research/realtime-api.md
[b-mgmt]: docs/research/management-capability-matrix.md
[b-web]: docs/research/web-api-stack.md

<!-- Selected ADRs -->
[adr-r001]: docs/decisions/ADR-R001.md
[adr-t001]: docs/decisions/ADR-T001.md
[adr-0012]: docs/decisions/ADR-0012.md
[adr-w001]: docs/decisions/ADR-W001.md
