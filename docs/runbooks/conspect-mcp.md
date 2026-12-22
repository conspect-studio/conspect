# Connect an MCP client to Conspect

Conspect serves native Streamable HTTP at `/mcp` on its control listeners. It supports MCP `2026-07-28` (`server/discover`) and `2025-11-25` (`initialize`). Both use stateless POST requests and JSON replies. There is no GET/SSE session or session ID. Tools need an existing Conspect bearer credential on **every** request. Use a dedicated scoped Viewer key for observation, or a scoped Operator key when changes are required. An existing JWT can be used only when the deployment already validates it for the control API. MCP does not start an OAuth flow, issue keys, or accept cookies. It is unavailable when the control API runs with authentication disabled.

## Install

Confirm the exact HTTPS origin with the appliance operator. Open `/.well-known/api-catalog` or `/.well-known/ai-catalog.json` on that origin to locate `/mcp/server-card`; install the Streamable HTTP remote from that card if your host supports Server Cards. Otherwise, configure the URL as `<trusted-origin>/mcp` and set the `Authorization` header to `Bearer <existing-token>` through your host's secret settings. Check the destination before supplying the credential. Do not export it in shared client configuration. Hosts that only support OAuth or the obsolete HTTP+SSE transport cannot connect directly.

For Claude Code, for example, set `CONSPECT_ORIGIN` and `CONSPECT_TOKEN` in your local environment, then run (Claude Code expands the variables at connection time):

```sh
claude mcp add --transport http conspect '${CONSPECT_ORIGIN}/mcp' \
  --header 'Authorization: Bearer ${CONSPECT_TOKEN}'
claude mcp list
```

To verify a connection independently:

```sh
curl --fail-with-body --silent --show-error "$CONSPECT_ORIGIN/mcp" \
  -H "Authorization: Bearer $CONSPECT_TOKEN" \
  -H 'Accept: application/json, text/event-stream' \
  -H 'Content-Type: application/json' \
  -H 'MCP-Protocol-Version: 2026-07-28' \
  -H 'Mcp-Method: server/discover' \
  --data '{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientInfo":{"name":"curl","version":"1"},"io.modelcontextprotocol/clientCapabilities":{}}}}'
```

Use a disposable or short-lived token for shell probes; arguments can be visible to local processes. Do not use curl redirect handling for a bearer request. For legacy clients ask to initialize `2025-11-25`, accept that version, then include `MCP-Protocol-Version: 2025-11-25` on every subsequent POST.

## Use tools and skills

Call `search_operations`, then `describe_operation` to see exact argument and safety requirements. Call `invoke_operation` with the operation name and those arguments. REST documentation is available at `/docs` and `/api/v1/openapi.json` in builds with OpenAPI. Do not assume a listed operation grants permission. REST roles, per-object/output grants, licence policy, and audit still apply. The returned `structuredContent.status` is the REST status, not the MCP transport status; `structuredContent.requestId`, when present, is the server-issued REST `x-request-id` for audit correlation. `202` means accepted, not applied. Read actual state to verify effects.

For example, list source demand with `{"operation":"source_status_list","limit":10}`. For an output route, invoke `output_plan` with a proposed routing document. Inspect the plan, tell the operator which output would change, and wait for approval before `output_take`. Writes require `confirm: true`; where required, use an operation-specific `idempotencyKey` and reuse it only for the exact same action. No MCP call installs new resources, credentials or network destinations. Inventory reads omit configuration bodies; REST errors expose only a status and a generic reason through MCP. List pagination uses `nextOffset`, not a revisioned snapshot. A result that cannot fit the limit fails explicitly rather than returning partial JSON.

Read [the Conspect control skill](../skills/conspect-control/SKILL.md) at `/mcp/skills/conspect-control/SKILL.md` or through `resources/read` at `skill://conspect-control/SKILL.md`. Both protocol versions expose the skill and this document as resources; modern clients also have `skills/list` and `skills/get` via the Skills extension. Public HTTP documents and the server card never contain tokens or live appliance data.

## Configure discovery

For the direct front door, set `[network] public_host` and `tcp_port` (falling back to `https_port` when TCP shares that port). Bare and bracketed IPv6 host literals are accepted. In `behind_proxy` mode the configured public host is advertised on the documented external HTTPS port 443, never the QUIC or internal proxy port. If the proxy uses some other public port, configure the client manually with its operator-confirmed URL; do not use the advertised card. If there is no network public host, MCP uses `[control] public_host` and optionally `public_scheme` (HTTP only for loopback). With neither host configured, the card asks for an explicit origin, and the API catalog uses same-origin relative links. The service never uses `Host` or forwarded headers to advertise a credential destination. Origins, when present on `/mcp`, must match the configured origin exactly. Bearer requests do not receive cross-origin CORS permission. Public discovery documents allow anonymous cross-origin reads.

- `/.well-known/api-catalog`: RFC 9727 linkset for the APIs on this origin.
- `/.well-known/ai-catalog.json` and `/mcp/server-card`: experimental AI Catalog and Server Card wire formats. SEP-2127 is Final as the extension charter; these formats are maintained separately and are not part of base MCP.
- `/mcp`: use runtime `server/discover` for capability negotiation, not the server card. There is no OAuth metadata unless a separate deployment explicitly provisions OAuth outside this service.
