# Runbook — account grants and the engine uplink (Android connect)

## What it is and why

An Android app signed in to a Conspect account connects to an engine with a
short-lived **grant** the backend signs (`cgr1.…`). The engine checks the grant
offline against the backend's **public** grant key, redeems it once for an engine
session (`ces1.…`), and from then on serves WHIP publish and WHEP/MoQ return
playback for that one object. Revokes reach the engine over its **uplink**, a
WebSocket to the backend that proves the engine's device key.

- Decided by: conspect#1070 step 4. Design note:
  [account-sessions-and-uplink.md](../architecture/account-sessions-and-uplink.md).
- Built only with the `heartbeat` Cargo feature (the `nvidia`, `apple`,
  `linux-vaapi` and `full` presets). Other builds ignore every variable below.
- **Off by default.** With `MULTIVIEW_ACCOUNT_GRANT_KEYS` unset nothing runs, no
  file is read or written, no network call is made, and a redeem answers `503`.
- Running it never affects the programme output: the uplink, the store and the
  sweep are control-plane tasks (invariants #1 and #10). A misconfiguration is
  logged and leaves grants off; the engine always starts.
- **But every change below takes effect only on a restart, and restarting the
  engine interrupts its programme output and drops every connected contributor
  (inputs, phones, viewers) until they redial. Make each restart off air**, in a
  maintenance window agreed with whoever is using the engine.
- Needs an engine release containing conspect `59b4734e` (v0.1.10 and earlier
  do not have account grants).

## The key: public half only

The backend's signing key and its key id are provisioned on the API Worker by the
web runbook `docs/runbooks/account-grant-signing-key.md` (conspect-studio/web).
That runbook records the **public** key beside the private one in the same
1Password item (field `public`, item "Conspect account grant signing key
<kid>", vault `Aperim`), and the key id in field `kid`.

The engine needs **only the public key and its id**. Never copy the private
key (`credential` field) to an engine. The public key is not a secret, but keep
it in the environment file rather than in the boot TOML so rotation is one edit.

The engine's format is `kid:<public>`, where `<public>` is base64url (no
padding) of the raw 32-byte Ed25519 public key, exactly as the web runbook
derives it. Several keys are comma-separated (rotation overlap).

## Turn it on

The engine reads its environment from `/etc/conspect/env` (`root`-owned, read by
`conspect.service`). Do not print that file; edit it in place.

1. **Device identity.** The engine must already be linked to the organisation:
   `MULTIVIEW_LICENCE_MACHINE_ID` (the engine id grants are issued to) and a
   device key in `MULTIVIEW_LICENCE_DIR` (default `/var/lib/conspect/licence/`).
   See [conspect-licensing.md](conspect-licensing.md). The licensing loop itself
   does not need to run.
2. **Trusted grant key.** Read the public key into the env file without echoing
   it (on the operator workstation, then over the usual private SSH stdin pipe):

   ```bash
   KID=ag-2027-01   # the key id, from the 1Password item's `kid` field
   ITEM="Conspect account grant signing key $KID"
   PUB="$(op read "op://Aperim/$ITEM/public")"
   # On the engine host: one line in /etc/conspect/env
   #   MULTIVIEW_ACCOUNT_GRANT_KEYS=<kid>:<public>
   ```

3. **Uplink** (so revokes arrive; without it every start holds new sessions for
   120 s and revokes reach the engine only through an operator):

   ```text
   MULTIVIEW_UPLINK=1
   MULTIVIEW_UPLINK_ORG=<organisation id>          # else MULTIVIEW_LICENCE_ORG
   MULTIVIEW_UPLINK_API=https://api.conspect.studio/v0   # else MULTIVIEW_LICENCE_API
   MULTIVIEW_UPLINK_BINDING_ID=<binding id>        # else MULTIVIEW_LICENCE_BINDING_ID
   ```

   Each `MULTIVIEW_UPLINK_*` variable falls back to its `MULTIVIEW_LICENCE_*`
   twin, so an engine already configured for licensing needs only
   `MULTIVIEW_UPLINK=1`. The API base must be `https://` (plain `http://` is
   refused except to a loopback host).
4. **Public address** the app dials, reported to the backend:
   `MULTIVIEW_PUBLIC_BASE_URL=https://<engine host>`. It must be reachable
   **from the phone's network** (usually the public internet, or the mobile
   network), not only from the studio LAN: the app dials it directly for the
   session, WHIP/WHEP and MoQ. An engine behind NAT with no public address or
   port forward is **not reachable yet**: connect succeeds but the phone cannot
   open the session. There is no relay or NAT traversal for account sessions
   today (connect contract §7).
5. Optional: `MULTIVIEW_ACCOUNT_GRANT_ISSUER` only if the backend issues from a
   non-default origin (default `https://api.conspect.studio`).
6. Restart, **off air** (the restart interrupts programme output and drops
   connected contributors; the socket unit keeps the listening ports open):
   `sudo systemctl restart conspect`.

## Verify

With an Admin API key. Its bearer is `admin.<secret>`; the bare secret answers
`401`. Read it into the shell without echoing it, and give it to `curl` on
standard input: in `-H "Authorization: …"` it would be visible in the process
list of that computer.

```bash
H=<engine host>
IFS= read -rs BEARER   # paste admin.<secret>, then Enter; nothing is shown
api() {                # usage: api GET /api/v1/account/status
  printf 'header = "Authorization: Bearer %s"\n' "$BEARER" |
    curl -sS -K - -X "$1" "https://$H$2"
}
api GET /api/v1/account/status
```

Run `unset BEARER` when you have finished.

Expect:

| Field | Healthy value |
| --- | --- |
| `enabled` | `true` |
| `store.restoredFrom` | `fresh` (first start) or `current` |
| `store.damagedCopy` | `null` |
| `clockSkew` | present within a minute of start, `warning: false` (fix time sync if `true`: more than 30 s off) |
| `authorisationRefreshed` | `true` once the uplink's first revoke sync finished |

Also check the log (`journalctl -u conspect`): no line starting `account grants
OFF` or `engine uplink OFF`. Each such line names its cause (a malformed key, a
missing machine id, a licence directory another process holds, an API base that
is not `https://`).

Then from the dashboard (or the backend), the engine reports its trusted key ids
in its capabilities (`grantKeyIds`); the id you set must be listed. A phone's
connect now succeeds; `GET /api/v1/account/sessions` (Admin) lists its session.

## Store and recovery

- `account-sessions.json` (in the licence directory, `0600`, hex digests only, no
  tokens) keeps sessions across restarts; `account-sessions.json.prev` is the last
  good generation; `account-sessions.lock` stops a second engine process using
  the same directory (that process logs a warning and leaves grants off).
- A damaged store never stops the engine. It is kept as
  `account-sessions.json.corrupt-<unix seconds>` and `restoredFrom` says what
  happened:
  - `previous`: the last good generation was restored. Phones whose session
    started after it get `401` and must connect again (a new grant).
  - `empty`: nothing could be read. Every older phone gets `401`; new connects
    answer `503` until the backend's full revoke sync arrives (needs the uplink).
  Keep the `.corrupt-*` file for diagnosis; delete it once examined.

## Rotate the grant key

Follow the web runbook's rotation: add the new `newkid:<public>` to
`MULTIVIEW_ACCOUNT_GRANT_KEYS` **beside** the old one, restart **off air**,
confirm the new id in `grantKeyIds`, then swap the backend secret; after a day
remove the old entry and restart **off air** again.

Changing the backend's key ends no session (running sessions never depend on the
key). The engine restarts are a different matter: each one interrupts programme
output and drops connected contributors, so plan both in a maintenance window.

## Turn it off

- **All of it:** remove `MULTIVIEW_ACCOUNT_GRANT_KEYS` from `/etc/conspect/env`
  and restart (off air: the restart interrupts programme output and drops
  connected contributors). Redeems and every `ces1.` request answer `503`;
  running app sessions end with the restart. `GET /api/v1/account/status` shows
  `enabled: false`. The store files stay (turning it back on restores those
  sessions); delete them only if the feature is retired for good.
- **One session:** `DELETE /api/v1/account/sessions/{id}` (Admin) ends it at once
  (`410 operator-ended` to the app). No restart: programme output and every
  other contributor are unaffected.
- **A leaked key:** whoever holds it can open new sessions on this engine until
  the engine restarts without that key. **The restart does not end sessions the
  key already opened**: a session never looks at the key again, is restored after
  a restart, and lasts until it is deleted or has had no connection for an hour.
  So, in this order:
  1. Now, without a restart: list `GET /api/v1/account/sessions` and `DELETE`
     every session you cannot account for. The list does not say which key opened
     a session.
  2. Remove that `kid:` entry from `/etc/conspect/env` and restart. The restart
     interrupts programme output and drops contributors, so if the engine is on
     air, decide with whoever runs the show. Until it is done, repeat step 1.
  3. After the restart, list the sessions again and delete any you cannot account
     for: some may have been opened between steps 1 and 2.
  4. Replace the key as the web runbook describes. If you cannot tell the sessions
     apart, delete them all: real users connect again with a new grant, which
     needs a trusted key.
- **A wrong key** (mistyped, or never used by the backend): correct the entry and
  restart, off air. No session can have been opened with it.
- **Uplink only:** remove `MULTIVIEW_UPLINK` and restart (off air). Grants still
  work; each start holds new sessions for 120 s, and revokes need an operator.
