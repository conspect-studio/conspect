# Account sessions and the engine uplink (#1070 step 4)

An Android app signed in to a Conspect account connects to an engine with a
short-lived grant that the backend signs (`cgr1.…`, contract draft 3). The engine
redeems it once for an engine session (`ces1.…`) that authorises WHIP publish,
WHEP and MoQ playback of one object. The backend revokes grants; the engine learns
of revokes over its uplink.

## Configuration (all off by default)

| Variable | Meaning |
| --- | --- |
| `MULTIVIEW_ACCOUNT_GRANT_KEYS` | Trusted grant keys, `kid:<base64url raw Ed25519 public key>[,…]`. Unset: grants are disabled (a redeem answers 503) and no uplink runs. |
| `MULTIVIEW_ACCOUNT_GRANT_ISSUER` | Expected `iss` (default `https://api.conspect.studio`). |
| `MULTIVIEW_UPLINK` | `1` runs the uplink. Needs the settings below. |
| `MULTIVIEW_UPLINK_ORG`, `MULTIVIEW_UPLINK_API`, `MULTIVIEW_UPLINK_BINDING_ID` | The uplink's own organisation, API base and binding id. Each falls back to its licensing twin below, so the uplink runs with or without the licensing loop. |
| `MULTIVIEW_PUBLIC_BASE_URL` | The origin apps reach this engine at; reported to the backend. |
| `MULTIVIEW_LICENCE_ORG`, `MULTIVIEW_LICENCE_API`, `MULTIVIEW_LICENCE_MACHINE_ID`, `MULTIVIEW_LICENCE_BINDING_ID` | The licensing settings the uplink falls back to: organisation, API base, this engine's machine id (the grant `aud`, always read from here), the binding id (the proof `instance_id`). `MULTIVIEW_LICENCE_ROOT` and `MULTIVIEW_LICENCE_TOKEN` are not needed by the uplink. |
| `MULTIVIEW_LICENCE_DIR` | The lease directory. The device key, `account-sessions.json` (hex digests only, 0600), its last good generation `account-sessions.json.prev` and the lock `account-sessions.lock` live here. |

Operator steps (turn on, verify, rotate, turn off):
[runbooks/account-grants.md](../runbooks/account-grants.md).

The uplink is built only with the `heartbeat` feature (the device key lives
there). A misconfiguration is logged and leaves grants disabled; the engine
always starts.

## Uplink

- Dial: `GET {api}/devices/{id}/link/challenge?orgId=` for a nonce, then the
  WebSocket `…/link?orgId=&nonce=` with `Conspect-Device-PoP` over `GET` and the
  full URL (ADR-0042). TLS uses rustls with an explicit aws-lc-rs provider and the
  webpki roots. Redirects are not followed.
- First frame: `capabilities` (webrtc sources as publish objects, outputs with a
  mix-minus `exclude` as returns, the public URL, transports, trusted key ids).
  The backend answers with the revoke sync.
- Every 4 minutes: an in-band re-authentication (`htm=REAUTH`,
  `htu=conspect:device-reauth:<id>`, ADR-0070).
- `grant-revoke` pages: end each session, persist, then acknowledge (at most 200
  ids per ack). Nothing is acknowledged when the store cannot persist. A
  `final:true` page opens redeeming.
- Disconnect: reconnect with exponential backoff and jitter, 0.5–60 s; a
  connection that lasted a minute resets it.

## Rules

- After every uplink (re)connect, and at start, a new session waits for the final
  revoke page, at most `SYNC_WAIT` (120 s). Meanwhile a redeem answers 503 with
  `Retry-After: 5`. 120 s is longer than a grant's 60 s redeem window plus skew,
  so a grant revoked while the uplink was down has expired by then. Running
  sessions and their redials are never held.
- A play of a return ends with `return-would-echo` (the publish never does)
  when the return stops leaving this installation's published audio out: a mic
  publish redeemed or admitted after it, or a changed mix-minus at start. It is
  re-checked at every play admission.
- Only a human decision ends a running session: a revoke (member removed, engine
  unlinked, organisation or account ended, the user's own revoke), an operator,
  the user's own stop, or a takeover by a newer grant for the same object.
  `endsAt` limits only starting; expiry, refresh failure, uplink loss, key
  rotation and restarts never end one. A session with no transport for an hour
  (`REDIAL_GRACE`) ends.
- Isolation (invariant #10): the uplink and the grace sweep are control-plane
  tasks. Every network wait has a timeout. They never touch the data plane.

## Operator status

`GET /api/v1/account/status` (Admin) shows:

- `store.restoredFrom`: `fresh`, `current`, `previous` or `empty`. A damaged
  store is kept as `account-sessions.json.corrupt-<unix s>` and never stops the
  engine. `previous`: the last good generation was restored; a phone whose
  session was opened after it gets 401 and needs a new grant. `empty`: nothing
  could be read; every older session gets 401, and no grant is redeemed until a
  full revoke sync completes (no `SYNC_WAIT` timeout).
- `clockSkew`: the engine clock minus the backend's HTTP `Date`, measured at
  every challenge; `warning` beyond 30 s (also logged).
- `authorisationRefreshed`.

A second engine process on the same licence directory finds the lock taken,
logs a warning and leaves account grants off.

## Accepted risks

- Uplink down: a revoke cannot reach the engine. A running session stays live
  until the uplink returns or an operator ends it
  (`DELETE /api/v1/account/sessions/{id}`, Admin).
- Backend not answering after a reconnect: past `SYNC_WAIT`, a grant minted after
  the reconnect and revoked before it is redeemed is still redeemed (at most 60
  s); the next sync that lands ends that session.
