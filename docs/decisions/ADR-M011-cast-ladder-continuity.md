# ADR-M011: Keep control across receiver media replacements

Accepted. Extends [the handoff decision](ADR-M011-cast-handoff.md).

## Problem and decision

CAF can replace the HLS media session with a new media ID when switching to
MoQ or WebRTC. The receiver keeps the original grant URL as `contentId`.
Treating this as a takeover leaves the app running when Stop revokes its
stream, so a subsequent request can show HTTP 404 instead of closing.

Only a per-session grant on the custom app opts in. Follow one active
replacement with a media ID on the same receiver transport and exactly the
same `contentId`. Never infer identity from a title, time window, blob URL,
shared rendition, or an interruption alone. Retain normal preemption when
proof is missing. No new sender commands, logs of URLs, or clock dependencies.
This is continuity of the stream, not proof that no other controller joined.

## Plan and recovery

Reproduce buffering, interrupted, replacement, playing and Stop with a
scripted receiver. Require one LOAD and a STOP only on positive identity;
exercise changed URL and transport as negative controls. Review the actor
and factory together. This is a Class-1 control change, with a Class-2 service
restart to install. Verify output progress and session counters. Restore the
prior executable on regression; no persistent state or API migration.
