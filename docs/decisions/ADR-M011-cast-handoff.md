# ADR-M011 addendum: engine ownership of Cast sessions

Status: accepted. Extends ADR-M011 and ADR-0111. Class 1 control operation; installing a new engine binary is a controlled reset.

## Decision

The engine owns discovery, sessions and their lifetime. A shared, bounded DNS-SD scan produces untrusted candidates, not device registrations. No result is normal. An operator can enter an authority instead. The SDK picker is optional: the Web Sender API gives a [session ID](https://developers.google.com/cast/docs/reference/web_sender/cast.framework.CastSession), not a reliable routable IP. It cannot provide the engine with a tunnel to a different LAN.

For direct HTTPS use the configured public host and effective TCP port unless the operator sets the media origin explicitly. Never use a sender's Host header. Per-receiver reservations serialize starts for the same authority; they cannot deduplicate alternate DNS aliases. Each session holds its own stream grant and actor. Same-feed streams may share the encoder; different feeds still require available outputs. A batch is not atomic: start in order, report the failed TVs and retain those selections for retry. Stopping one must not revoke any other grant.

An authenticated writer can transfer only their own live grant. Recheck authorization, screen the dial address and verify the exact running receiver app, session and media content ID before accepting ownership. A recent transport peer from an admitted receiver report is only an address hint. It is not identity. Do not infer an address from forwarded headers. Supply the actual TCP authority for proxies, NAT or groups. Do not send a token, LOAD, LAUNCH or STOP while probing. A mismatch or timeout leaves the sender in charge. Keep pending records invisible. Serialize acceptance against timeout; finish cleanup or the event and audit even on HTTP disconnect. A repeat of a completed transfer returns the same session. Only then may the sender leave without stopping playback.

## Consequences and recovery

Control tasks wait on the receiver; no frame, tick or encoder waits on a control task. No new media queue, output clock, input dependency or client callback enters the data plane. The deadline bounds the verification window, not receiver reachability. Missing content identity, alternate origins and unreachable networks can prevent transfer. No durable receiver address or token is written by handoff. This does not import arbitrary third-party Cast sessions.

Verify and operate as in [the Cast runbook](../runbooks/cast.md). Stop only the affected session. To undo a release, quiesce the service and activation socket, restore the prior binary and matching UI path settings from verified backups, validate configuration, restart and check health and existing outputs. Ephemeral sessions require a new start after restart.
