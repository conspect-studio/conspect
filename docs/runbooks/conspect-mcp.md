# Connect an MCP client to Conspect

Conspect serves native Streamable HTTP at `/mcp` on its control listeners. It supports MCP `2026-07-28` (`server/discover`) and `2025-11-25` (`initialize`). Both use stateless POST requests and JSON replies. There is no GET/SSE session or session ID. A client signs in with a browser, or sends an existing Conspect bearer credential on **every** request. With a bearer credential, use a dedicated scoped Viewer key for observation, or a scoped Operator key when changes are required. An existing JWT can be used only when the deployment already validates it for the control API. MCP does not issue Conspect keys or accept cookies. It is unavailable when the control API runs with authentication disabled.

## Sign in with a browser

Use this for clients that support OAuth, for example Claude, Claude Code, ChatGPT and VS Code. You need a Conspect key. The app never receives it.

1. Add `https://<your Conspect host>/mcp` as a remote MCP server in the client. Do not add a header. If the client asks for a client ID and a client secret, see [Home Assistant and other apps with a client secret](#home-assistant-and-other-apps-with-a-client-secret).
2. The client opens the Conspect page in your browser. Check the app web address and where you go back to. Continue only if you just started this yourself.
3. Paste a Conspect key: the admin key or a scoped key.
4. Choose **View only** or **Operate**. Operate can change what is on air.
5. Choose **Connect**. The browser returns to the app.

For Claude Code: `claude mcp add --transport http conspect https://<your Conspect host>/mcp`, then `/mcp` in a session to sign in.

What the app can do:

- It can never do more than the key allows. If the key's role or scopes change, the app's access changes with it.
- It can use `/mcp` only. The REST API, WebSocket and media endpoints refuse its token.
- It stays connected for up to 90 days. If it is not used for 30 days, it is disconnected sooner.
- Audit entries name it as `oauth:<id>` and give the key in `parent_key_id`.

### Home Assistant and other apps with a client secret

Home Assistant asks for an OAuth client ID and client secret. An administrator registers it once in Conspect to get them. You need an administrator key without scopes to register the app, and any Conspect key to sign in.

1. Register Home Assistant:

   ```sh
   curl -fsS -X POST "$CONSPECT_ORIGIN/api/v1/registered-apps" \
     -H "Authorization: Bearer $CONSPECT_TOKEN" -H 'Content-Type: application/json' \
     --data '{"app":"home_assistant"}'
   ```

   The answer has `client_id` and `client_secret`. **The secret is shown only this once.** Keep it until step 5.

2. In Home Assistant, open **Settings > Devices & services**, choose **Add integration** and pick **Model Context Protocol Client**.
3. Enter `https://<your Conspect host>/mcp` as the server URL.
4. Home Assistant asks for application credentials. If it shows a menu, choose **Set up new credentials**. Do not choose **Use existing credentials** when you saved a wrong client ID before: Home Assistant uses it again without asking.
5. Enter a name, for example "Conspect", then the client ID and the client secret from step 1. If Home Assistant then shows a list of credentials, select this name. An older one can be selected already.
6. The Conspect page opens. It must say "Added by an administrator". Paste a **Conspect key**, not the client secret: `admin.<secret>` or `<key id>.<secret>`.
7. Choose **View only** or **Operate**, then **Connect**.
8. The browser goes to my.home-assistant.io, which forwards it to the Home Assistant saved in this browser. If it asks for an address, enter the address of your own Home Assistant. Choose **Link account** if Home Assistant asks.

Home Assistant renews its access by itself. In Home Assistant, a conversation agent can use the tools after you select Conspect in its settings.

If your Home Assistant does not use My Home Assistant (`my:` or `default_config:` is not in its configuration), register it with its own address: `{"app":"home_assistant","address":"https://home.example.com"}`. Use the address that you open in the browser. It must be `https://` with a host name, or `http://localhost:8123`. For another address, such as `http://homeassistant.local:8123`, turn on My Home Assistant.

For another app, give the return addresses from its documentation: `{"app":"other","name":"My app","redirect_uris":["https://app.example.com/callback"]}`. The app must use PKCE `S256` and send `resource`. It can send its secret as `client_secret_post` or `client_secret_basic`.

List the registered apps, or remove one and all its connections:

```sh
curl -fsS "$CONSPECT_ORIGIN/api/v1/registered-apps" -H "Authorization: Bearer $CONSPECT_TOKEN"
curl -fsS -X DELETE "$CONSPECT_ORIGIN/api/v1/registered-apps/<client_id>" -H "Authorization: Bearer $CONSPECT_TOKEN"
```

To replace a lost secret, or after an app was removed:

1. In Home Assistant, delete the Model Context Protocol Client entry for Conspect. **Reconfigure** does not help: it uses the old client ID again.
2. In **Settings > Devices & services**, open the three-dot menu, choose **Application credentials** and delete the old credentials. Home Assistant refuses this while an entry uses them.
3. In Conspect, remove the app if it is still registered. Then start again at step 1 above.

Disconnecting an app, as described next, ends one connection but keeps the app registered.

### Disconnect an app

An administrator can list and disconnect apps:

```sh
curl -fsS "$CONSPECT_ORIGIN/api/v1/connected-apps" -H "Authorization: Bearer $CONSPECT_TOKEN"
curl -fsS -X DELETE "$CONSPECT_ORIGIN/api/v1/connected-apps/<id>" -H "Authorization: Bearer $CONSPECT_TOKEN"
```

The list is in `apps`. `sign_in_url` is the address to add in a client; it is `null` when the front door does not serve sign-in.

`204` means disconnected. `404` means it was already gone. `503` means that the change was not saved: the app is refused now but may be able to connect again after a restart. Try again.

To disconnect every app that used one key, change that key's secret or remove the key, then restart Conspect. With no `MULTIVIEW_CONTROL_TOKEN`, the admin key changes on every start, so apps connected with it are disconnected by a restart.

### Requirements

- The network front door with `[network] public_host` and HTTPS. The `[control]` listener does not serve sign-in.
- Authentication enabled, and a run from a configuration file. Connections and registered apps are stored in `.multiview/oauth` beside it. The path of the configuration directory must not contain a symlink, or sign-in stays off. On macOS, `/tmp` and `/var` are symlinks: use `/private/tmp` or `/private/var`, or keep the configuration somewhere else.
- Outbound HTTPS from the server. For each sign-in it reads the app's public description from the app's own web address. A registered app does not need this.

### If it does not work

| You see | Do this |
|---|---|
| The client says the server does not support sign-in | Check that `/.well-known/oauth-protected-resource/mcp` answers on the public host. If it is 404, check the requirements above. The log has `browser sign-in for MCP clients is ready` when it is on, and `browser sign-in for MCP clients is off` with an `error` when its storage cannot be used. |
| "Conspect could not verify this app" | The server could not read the app's description, or the return address is not registered in it. Check outbound HTTPS. The log line `MCP sign-in refused: app not verified` has the `reason`. |
| The same page, for a registered app | The client ID is not registered on this server, or the app returns to another address than the registered one. Compare the client ID with `/api/v1/registered-apps`. For Home Assistant, check whether it uses My Home Assistant. |
| Home Assistant stops after the Conspect page with an authorization error, or the log has `MCP sign-in: wrong client secret` | The client secret is wrong or its app was removed. Remove the app, add it again and enter the new client ID and secret. After 10 wrong secrets the server answers 429 to further wrong ones; the right secret always works. |
| The log says `registered apps are off` | `.multiview/oauth/registered.json` cannot be used. Other apps still work. It must be a 0600 file owned by the service user. If it is corrupt, move it away and restart, then register the apps again. |
| "This app sent a request Conspect cannot use" | The client asked for something that Conspect does not accept. Check that the URL in the client is exactly `https://<your Conspect host>/mcp`. |
| "Conspect cannot connect apps right now" | Too many apps are connected (256 at most, counting sign-ins that are not finished). Disconnect unused apps in Settings, then try again. The log line `MCP sign-in refused` has `error="temporarily_unavailable"`. With `error="server_error"`, the server could not make a sign-in request: check the host. A disk that cannot save does not show this page; see the 503 row below. |
| "This request has expired" | Pages last 5 minutes and work once. Start again from the app. |
| "Too many attempts" | Wait for the time shown, then start again from the app. |
| The app asks you to sign in again | It was disconnected, its key changed, or a sign-in answer was lost. |
| Apps are disconnected after a change of the server clock | If the server clock is set more than 30 days ahead, connected apps are disconnected at their next renewal or at the next server start, and must sign in again. A step of more than 90 days ends them even if they were just used. The server cannot tell this from time that really passed. |
| The app or the client reports 503 | Connected-app changes cannot be saved. The log has `MCP sign-in: token request failed` or `connected app could not be removed from storage`. Check the disk that holds the configuration directory. |
| The log says `browser sign-in for MCP clients is off: check .multiview/oauth beside the configuration file (directory 0700, file 0600, no symlink)` | With `error=storage did not answer within 5 s`, check the disk, then restart. Otherwise: the directory must be 0700 and the file 0600, both owned by the service user. If the file is corrupt, move it away and restart. All apps must then sign in again. |

Some clients cannot use this: they need Dynamic Client Registration, or they support neither client metadata documents nor a client ID and secret. Gemini CLI was reported to be one of them in October 2026. Give these clients a bearer key as described next.

## Install with a bearer key

Confirm the exact HTTPS origin with the appliance operator. Open `/.well-known/api-catalog` or `/.well-known/ai-catalog.json` on that origin to locate `/mcp/server-card`; install the Streamable HTTP remote from that card if your host supports Server Cards. Otherwise, configure the URL as `<trusted-origin>/mcp` and set the `Authorization` header to `Bearer <existing-token>` through your host's secret settings. Check the destination before supplying the credential. Do not export it in shared client configuration. Hosts that only support the obsolete HTTP+SSE transport cannot connect directly.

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
- `/mcp`: use runtime `server/discover` for capability negotiation, not the server card. Where browser sign-in is served, its 401 answer names the OAuth metadata.
- `/.well-known/oauth-protected-resource/mcp` and `/.well-known/oauth-authorization-server`: on the front door only, and 404 when browser sign-in is off.
