# Public MG02 / MC02 v2 interoperability fixture

**TEST ONLY.** Every key, root, identity and clock here is a public synthetic
constant. Never configure a service with these values. This is not an issuer,
a key store, a payment test or evidence of live delivery.

From `tools/media-crypto`:

```sh
cargo run --locked --quiet --example vectors | cmp - test-vectors/mg02-mc02-v2.json
cargo test --locked --test authority_root
```

The example takes no input. It checks the fixture with the crate's `Receiver`
and writes deterministic JSON to stdout. The integration test also compares
the output against the independent, pinned authority-root wire constants.

For a second implementation, decode hex as bytes. Offsets are zero-based;
multi-byte integers are big-endian. Start with `mg02_identities`, the public
verification key and `mg02_verification.accept_clock`. Check the grant, then
open `mc02.wire_hex` at `mc02.decrypt_clock` and compare the plaintext. The
canonical object uses the first delivery's transport identity. The wire is
the header (AAD), 32 ciphertext bytes and a 16-byte tag, in that order.

Run each grant probe independently with its own wire and clock. For object
probes, accept the canonical grant first. Use a new receiver per `fresh` case
and a single receiver for all `ordered` cases, in array order. Pass each
case's transport identity independently of the header. Compare `observed`
with the result, including rejection of a replay followed by acceptance of
the next counter. The two structural grant failures use the canonical accept
clock and the modified wires in `mg02_verification`.
