# Browser preview TURN credential issuer

This management-plane change is Class-2: environment configuration is read once at startup; restart the control service to change it. It does not change native TURN or media-engine configuration.

## Startup values

Inject `MULTIVIEW_BROWSER_TURN_URLS` and `MULTIVIEW_BROWSER_TURN_SECRET` as environment **values**. Resolve the secret in the deployment secret manager before starting the process: a literal `op://` reference is not a value and is rejected (including leading whitespace). Never log the secret or issued credentials. Do not put secrets in tracked files or browser bundles.

URLs are a comma-separated operator allowlist, at most eight entries and 4096 bytes total. Each entry must be exactly `turns:DNS-hostname:443?transport=tcp`; no spaces, controls, userinfo, IP literals, alternate ports, plaintext `turn:`, UDP, or omitted transport. Use DNS A/AAAA records for dual-stack relay infrastructure. The secret is at most 4096 bytes; empty or whitespace-only values are invalid.

Only **both variables absent** selects host-only mode (`iceServers: []`). Partial, non-Unicode, empty, unresolved-reference or otherwise invalid configuration fails closed with generic HTTP 503 after authorization; it never silently downgrades to host-only.

## API and authorization

Fetch fresh configuration before every new browser `RTCPeerConnection`:

- `GET /api/v1/preview/program/ice-config`
- `GET /api/v1/preview/inputs/{id}/ice-config`

The issuer requires authenticated write-capable principals and the same source-scope authorization as preview WHEP. Auth-disabled deployments cannot mint credentials. Authorization runs before rate admission and credential generation. Responses, including extractor 401, authorization 403, rate 429 and unavailable 503, are `Cache-Control: no-store`.

The response lifetime is fixed at **300 seconds** (also the host-only refresh deadline). TURN REST usernames contain an expiry prefix and a stable opaque principal suffix: base64url HMAC-SHA256 of a domain separator plus `principal.key_id`, keyed by the shared secret. Passwords use the coturn-compatible base64 HMAC-SHA1 of that full username. No raw key id, token or personal information is emitted. Changing the shared secret changes pseudonyms. The suffix is stable, but full expiry-prefixed usernames change; coturn per-username quotas alone therefore cannot enforce a principal-wide quota across refreshes.

Issuance uses bounded, approximate hashed buckets: 4096 cells each for principal (burst 20, refill 2/s) and principal/source (burst 5, refill 1/s). Hash collisions may share capacity and reject unrelated callers. These are process-local request limits, not global relay allocation or bandwidth quotas. HTTP 429 returns `Retry-After: 1`.

## Security boundary and external infrastructure owner

These credentials are bearer access to TURN, **not source-scoped credentials at coturn**. Application authorization controls issuance only. Credential expiry or application-key revocation is not instant media revocation: already established allocations/media can persist according to TURN refresh/allocation semantics. Fetching fresh configuration does not revoke existing peer connections. Relay-side allocation lifetimes and explicit teardown/revocation must be handled operationally.

The external secure-infrastructure owner must provide TLS certificates, DNS A/AAAA, TCP/TLS 443 availability, shared-secret injection/rotation, restrictive peer ACLs (including private/metadata/loopback destinations), global allocation/bandwidth quotas, abuse controls, and monitoring. This backend patch does not provision or validate that infrastructure. External Edge connectivity remains unresolved until independently demonstrated.

Scope is browser **program and input preview only**. Output WHEP retains its separate token contract. When the login gate explicitly reports authentication disabled, local WHEP continues without requesting managed credentials. Native clients and infrastructure are unchanged.

The authenticated player requests configuration per attempt (10-second deadline), then gathers candidates for up to 15 seconds before sending a complete offer. A failed issuer request or insufficient remaining lifetime leads to a labeled still preview with manual retry, not an unconfigured peer. Normal playback allows both direct and relay candidates. A successful preview alone does not prove TURN connectivity: verify the selected relay candidate pair and advancing media in an authorized relay-only environment without recording credentials or SDP.
