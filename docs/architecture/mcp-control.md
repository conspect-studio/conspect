# Conspect MCP control boundary

Issue #1003 adds a management-plane transport, not a second control implementation. A stateless RPC listener sits beside REST inside the existing IP, API key and concurrency limits. It accepts one bounded JSON message per POST. It has no session table, stream subscription, server-initiated requests, delivery queue or engine-side task. Both protocol eras use the same implementation of the tools and resources.

## Authority and admission

The outer MCP request authenticates with the ordinary control credential verifier or, on the front door, with a connected app's access token; unlike REST it rejects trusted-network mode. Public documents do not authenticate or inspect the caller. An invocation chooses a static reviewed operation. Its only path interpolation is a validated single object ID. MCP constructs an in-process request to the existing config-lock- and audit-wrapped REST router. The REST handler independently authenticates that caller's bearer, applies current role and object/output grants, and uses its own validation, admission, idempotency and audit paths. MCP never attaches a privileged principal, starts a network fetch, forwards inbound headers wholesale, or accepts a requested URI, HTTP method, cookie, arbitrary query or credential. The enclosing rate limit is not applied a second time to the synthetic request.

### Connected apps

Browser sign-in ([ADR-W036](../decisions/ADR-W036.md), #1072) lets an operator connect an app with an existing key. An app without a metadata document, such as Home Assistant, needs a client ID and secret from an administrator ([ADR-W037](../decisions/ADR-W037.md), #1139). Code is in `crates/multiview-control/src/oauth/`.

For a connected app there is no bearer to forward. MCP resolves the token to a principal, charges the per-key limit under the grant id, and passes the principal in a crate-private request extension. `routes::authenticate` is the only reader of that extension, so every extractor sees the same principal. The token itself goes no further, and no other route accepts it.

The grant id `oauth:<id>` is the idempotency scope, the rate-limit bucket and the audit actor. `AppState::audit` adds the parent key. A route that looks an id up in `ApiKeyStore` finds nothing for a grant and fails closed. Do not add such an operation to the allowlist. The test `every_allowlisted_operation_works_through_a_grant` reads the served allowlist and fails for an operation it does not know.

| Listener | Router | Sign-in |
|---|---|---|
| `[control]` listen, plain or with `[control.tls]` | `Surface::Admin` | No |
| Front door TCP and HTTP/3, static certificate | `Surface::FrontDoor` | Yes |
| Front door TCP and HTTP/3, `[network.tls]` | `Surface::FrontDoor` behind the setup gate | Yes, once a certificate is installed |

Only the admin router starts background relays and samplers. Both routers share one state.

The operation table is the security allowlist. Do not derive it from OpenAPI. Review each new operation for dependent-object grants, secret and URL projection, middleware, side effects, cancellation and retry semantics. Configuration, account and admin operations are absent. Source and player operations act only on existing resources. Switcher command bodies are limited to preview select, cut and auto; the switcher snapshot also requires an unscoped reader because it contains current selection and transition identities. Output planning stays on the output route branch. Output inventory enforces the output axis as well as the REST object filter. Stored inventory documents are projected to identity fields, not exposed to MCP even for an administrator. MCP suppresses REST error details, which can include internal IDs or user-provided strings.

A write requires a positive confirmation argument; the client must obtain user approval for the exact action. This argument is not an auth grant or proof of human approval. Operations that support idempotency require the client to supply a retry key. A plan does not reserve capacity; the REST handler rechecks admission on dispatch. Timeouts or oversized results do not prove a write never happened. The client should read actual state before any retry. No code waits on MCP in the data plane; all existing engine seams retain their nonblocking command-bus behavior.

## Bounds and discovery

The body limit is 64 KiB and the body-read timeout is 10 seconds. An in-process REST operation has a 12-second deadline and a 512 KiB response collection limit. Results are capped to roughly 32 KiB before encoding the structured and text fallback forms. Lists are projected in pages of at most 50 results after scope checks; an oversized REST collection can fail before pagination. Pagination is over the current REST snapshot, not a persistent server cursor.

The public URL comes from trusted startup config. The service never uses request Host or forwarded headers for discovery or Origin validation. Public pre-connection metadata is distinct from authenticated runtime negotiation. The server card and the 401 answer describe browser sign-in only where it is served. See the [connection runbook](../runbooks/conspect-mcp.md) for the published paths and protocol versions.
