# ADR-W036: Browser sign-in for MCP clients

- **Status:** Accepted
- **Area:** Web/API / Security
- **Date:** 2026-12-24
- **Source:** [Issue #1072](https://github.com/conspect-studio/conspect/issues/1072)
- **Extended by:** [ADR-W037](ADR-W037.md), for apps that need a client ID and secret

## Context

`/mcp` accepted only an existing Conspect bearer key. Hosted MCP clients cannot send one: they need OAuth. Giving each client a long-lived key also makes one app hard to remove without changing the key for all of them.

## Decision

Conspect is its own OAuth 2.1 authorization server for `/mcp` only, per MCP authorization 2026-07-28: authorization code with PKCE `S256`, public clients identified by Client ID Metadata Documents, RFC 9728 and RFC 8414 metadata, RFC 7009 revocation.

- **Authority comes from a Conspect key.** The operator pastes a key on a server-rendered page and allows View only or Operate. Every request computes the effective principal from the key as it is now: the lower role of the two, with the key's current scopes. Admin is never issued. A key that is removed, or whose secret changed, ends its connections. Each connection keeps an HMAC-SHA256 verifier of the key's secret under a persisted random pepper, because the key store's own pepper changes on every start.
- **The token works on `/mcp` only.** MCP hands the resolved principal to its in-process REST call through a crate-private request extension, never the token. `routes::authenticate` is the only place that honours it. The principal id is `oauth:<id>`; no config key or JWT subject may use that prefix.
- **Front door only.** Sign-in is served on the front-door router, with the configured HTTPS origin as issuer. The `[control]` listener has no OAuth route and keeps the plain `Bearer` challenge. The front door now always gets its own router; before, a door with a static certificate shared the `[control]` listener's.
- **Storage.** One private file, `<config-dir>/.multiview/oauth/grants.json`, holds digests only. A rotation or revocation is on disk before it is answered. Codes and open pages stay in memory. All tables are bounded. An unusable file turns off sign-in and nothing else.
- **No answer before consent.** An error found before the operator answers shows a page with a link. It never redirects, because anyone can publish a client document.

## Rationale

A second identity system would need its own users and recovery. The operator already holds a key, so sign-in only narrows and delegates it. Client documents need no registration endpoint, which would be an unauthenticated write.

A refresh token carries its connection id and a server tag. A retired token is therefore recognised without a list of every past digest, and a made-up token that names a known id ends nothing.

## Alternatives considered

| Alternative | Rejected because |
| ----------- | ---------------- |
| Dynamic Client Registration | Deprecated in MCP 2026-07-28, and an unauthenticated write. |
| An external identity provider | An appliance must work without one. |
| Signed self-contained access tokens | They stay valid after a revocation until they expire. |
| Passing the token to REST | REST would then have to accept it. |
| A custom-scheme redirect | Any local program can claim the scheme, and the page policy would have to allow a whole scheme. |

## Consequences

- Clients without client metadata documents need an administrator to register them ([ADR-W037](ADR-W037.md)). Clients that authenticate only with a key pair still need a bearer key.
- The server fetches one public HTTPS document for each sign-in page. The fetch refuses private addresses, redirects and proxies, and is bounded in size, time and number. A site without outbound HTTPS cannot use sign-in.
- A generated bootstrap admin key changes on every start, so connections approved with it end at restart.
- The guarded fetcher needs the `catalogue` feature. Every release preset has it. Other builds have no sign-in.
- Everything runs on the control plane. Nothing reaches the output clock (invariants 1 and 10).
- Sign-in shares the front-door runtime with HLS, the API, HTTP/3 and WebRTC. These limits keep it from taking that runtime down:
  - Each save runs on a thread of its own, one at a time. It does not use the runtime's blocking pool, which serves HLS files and is waited for at shutdown.
  - At most 32 changes wait for a save. More get 503 with `Retry-After` at once. An administrator's disconnect has 4 further places.
  - Codes and tokens that this server does not know are refused without a place in that queue. The exception is while a change is not saved: a repeat must then reach the disk.
  - Requests are limited per address, and all requests together by the management-plane limits (ADR-W028).
  - At start, loading the store and pruning it have 5 s each. After that sign-in stays off and the engine starts.
- With a disk that hangs, sign-in, renewal and disconnecting stop. A disconnected app is refused at once in memory, but only a saved change survives a restart.
- `tests/oauth_isolation.rs` in `multiview-cli` proves this with a blocked save and 600 callers.
