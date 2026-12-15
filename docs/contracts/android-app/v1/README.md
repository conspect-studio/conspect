# Android app contract fixtures, v1 (ADR-0115 slice 0)

Shared, proposed fixtures for the Conspect Android app ([ADR-0115](../../../decisions/ADR-0115-conspect-android-app.md)).
The web repository owns the OpenAPI document; these files are the consumer side. No runtime route or grant is
enabled by them.

| File | What it pins | Consumer test |
|---|---|---|
| `dpop-proofs.json` | RFC 9449 DPoP proofs for the `android-keystore-p256` profile, the reserved and disabled `tizen-p256` profile, and the negative cases (wrong `htm`/`htu`, missing `ath`, bad signature, `alg: none`, private JWK, wrong `typ`, replayed `jti`, unknown profile, bearer downgrade) | `clients/androidtv/app/src/test/.../ContractFixturesTest.kt` verifies every case with a reference verifier |
| `app-state-machine.json` | `unlinked → pending → linked/offline → ready → active` transitions and forbidden ones | same test: every state reachable, forbidden events absent |

The DPoP fixture `dpop` fields use **`dpop-ref:<id>` symbolic test-only references**, not compact JWTs. The consumer test creates a fresh
P-256 keypair in memory for each case, materializes a signed proof, and discards the private key at process end; no
private scalar or compact proof is stored in this repository. Negative cases apply their named mutation at runtime.
The published `publicJwk` remains a public thumbprint test vector, independent of the ephemeral signing key; the test computes its RFC 7638 thumbprint at runtime.
The verifier clock is fixed (`verifierClock.now`), cases are evaluated in file order against one replay cache, so
`android-replayed-jti` must fail after `android-device-authorization` passed.

## Proposed P-256 vectors (`p256-proposed-vectors.json`) — proposed, non-live

Small public vector for web#580 review: fixed public JWK + RFC 7638 thumbprint, one ES256 signature in both fixed-width raw
(`r||s`, 64 bytes) and DER form, fixed demo origin (`https://demo.conspect.example`) and fixed clock, a proposed `nonce`, `ath`, and
`proposal_sha256` (SHA-256 of the exact proposal text bytes), plus five expected rejections (changed proposal bytes, changed digest claim,
wrong nonce, wrong `ath`, flipped signature bit). Everything is **proposed**; the endpoint and issuer are **not accepted** and nothing is live.
The vector was generated off-device by a throwaway software key that was destroyed. It is **not** an Android Keystore key and proves nothing
about Keystore; no private key is checked in. Consumer test: `ProposedP256VectorsTest.kt`. A device Keystore check is not included.
