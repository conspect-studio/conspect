# ADR-W037: Registered apps for browser sign-in

- **Status:** Accepted
- **Area:** Web/API / Security
- **Date:** 2026-12-26
- **Source:** [Issue #1139](https://github.com/conspect-studio/conspect/issues/1139). Extends [ADR-W036](ADR-W036.md).

## Context

Browser sign-in accepts only clients that publish a metadata document. Home Assistant's MCP client does not: it asks its user for an OAuth client ID and client secret. MCP authorization 2026-07-28 allows this as pre-registration.

## Decision

An administrator registers the app. Conspect gives it a client ID and a client secret. Everything else in ADR-W036 stays: the operator still pastes a Conspect key and chooses View only or Operate.

- **Two kinds of client.** A registered app is its own record type with a random ID, `app-<32 hex digits>`. It is never fetched and can never be a URL. Codes, grants and refresh tokens keep the kind, and the kind alone decides how the client authenticates. Metadata-document clients stay public, and one that sends a secret is refused.
- **The secret comes first.** The token and revocation endpoints check the secret of a registered app before any other rule. Without it a request changes nothing: a stolen code cannot be used up, and an old refresh token cannot end a connection. The secret is 256 random bits. Only its SHA-256 digest is stored, and it is compared in constant time.
- **Limits count failures only.** A wrong secret counts for its address and for the app. The count is made after the check, so a right secret always passes. Nobody can lock an app out by guessing.
- **A second file.** `registered.json` holds the registered apps and all their grants. `grants.json` keeps the exact format of v0.1.10.
- **Administration needs a Conspect key** of an unscoped administrator. A JWT, a scoped key and a server without authentication are refused.

## Rationale

v0.1.10 refuses a grant file with an unknown field or version, and then turns off sign-in as a whole. Registered apps in the same file would break sign-in after a rollback. With a second file, v0.1.10 keeps working for the apps it knows, and no registered app has access while it runs. One file for the app and its grants also makes removal one save.

`registered.json` has its own refresh key but no pepper. The verifier of the approving key uses the pepper in `grants.json`, because each key is registered once, with one pepper. The consequences:

| Event | Result |
| ----- | ------ |
| `registered.json` is lost | Its apps and their connections are gone. |
| `registered.json` is unusable | Registered apps are off and the file is left alone. Other sign-in works. |
| `grants.json` is lost | A new pepper is made. All connections end at the next start. Registered apps stay and sign in again. |
| `grants.json` is unusable | Sign-in is off as a whole. Neither file is changed. |
| The approving key is changed or removed | Its connections end at the next start. |

## Alternatives considered

| Alternative | Rejected because |
| ----------- | ---------------- |
| Dynamic Client Registration | An unauthenticated write, and deprecated in MCP 2026-07-28. Home Assistant does not use it. |
| A public client ID without a secret | Home Assistant's form requires a secret. A secret also protects a stolen code or refresh token. |
| A new version of `grants.json` | A rollback to v0.1.10 would turn off sign-in for every app. |
| Showing the secret again later | It would have to be stored in a form that can be read. |
| Refusing an app after many wrong secrets | Anyone who knows the client ID could lock the app out. |

## Consequences

- At most 64 apps with at most 8 return addresses each. Connections of both kinds share the limit of 256.
- A registered return address is HTTPS with a host name, or HTTP to this computer. A Home Assistant at a plain `http://` address on the network must use My Home Assistant.
- My Home Assistant forwards to the installation that is saved in the browser. Conspect cannot see which one that is, and the sign-in page says so.
- A lost secret cannot be recovered. Remove the app and add it again.
- When a removal cannot be saved, the app is refused in the running process and stays in the list. A restart before a successful repeat could let it connect again.
