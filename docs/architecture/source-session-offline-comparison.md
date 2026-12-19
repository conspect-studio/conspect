# Source-session comparison (#852, #850) — HOLD

This is a synthetic decision table, not an accepted grant or protocol. It
cannot authorize capture. It adds no runtime path, broker pin, transport,
credential, grant issuance, network check or Android change.

## Reproduce offline

Use Python 3.10+ and an existing local copy of the [Web #770 evidence at
cc81a1c8](https://github.com/conspect-studio/web/tree/cc81a1c8f14a1d0cb9e6808b3e2189b30ad69e51/docs/contracts/app-install/source-session-evidence).
The manifest SHA-256 is `f5b997608dbc3604d8b17647d7f041435321b5b6756f573cc8c7d46d733121cc`.
The comparison checks the exact vector file digest before parsing. No Web
code executes. The first command runs independent tests without Web files.

```sh
python3 scripts/test_source_session_evidence.py
python3 scripts/test_source_session_evidence.py "$WEB/docs/contracts/app-install/source-session-evidence/vectors.json"
```

All 76 outcomes in 13 pinned cases agree. The local tests also vary each of
14 identity fields on both tracks for Start, callback, Stop, loss and both
revoke actions. They check that wrong-session events cannot close the current
session, and that right or consent loss on an active track closes that track
only. The comparator intentionally rejects a non-publish approval immediately;
the Web example checks operation on Start. Agreement on this corpus is not
equivalence on arbitrary inputs. Neither model validates an actual grant.

## Differences at engine main 04f360206

The Android link model is distinct from independent local camera, microphone
and ISO consumers. In `clients/androidtv/app/src/main/kotlin/studio/conspect/cast/tv/link/`:

- `LinkModel.kt` separates per-instance camera and mic rights. `SourceKey`
  identifies instance and kind, not an exact resource. `ActiveShare` lacks
  destination revision, grant epoch and revoke generation.
- `LinkMachine.kt` requires a camera and refuses a second Start while active.
  The examples permit microphone-only and separate Starts. Deselect, denial or
  loss of an active source can stop the entire Android share. The examples
  close only the affected track and keep the peer callback valid.
- Revocation uses instance and approval IDs. The examples fence events by
  the whole approved tuple. They **do not** define how a trusted update to a
  newer generation invalidates an old session. Equality with old approval
  alone cannot establish present authority. A stale callback is not that
  update. Resolve this distinction before any live integration.

The engine still needs accepted inventory and per-object authority, current
permission checks, callback fencing across sessions, scoped teardown, and
proof of independent ISO and programme continuity. Pairing, broker success,
this replay and generic WHIP each confer no source rights.
