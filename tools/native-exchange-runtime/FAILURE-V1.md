# Joined native proof failure protocol v1

Set `CONSPECT_NATIVE_FAILURE_V1=1` only on the native evidence executable.
Presence selects closed mode, even if the value is empty. No other argument,
validation, retry budget or deadline changes. Without it, local diagnostics
remain available. Success still requires zero exit and the expected proof on
stdout. Never interpret stdout on failure; a late lease-release failure can
follow an otherwise valid media report.

For exit 1 only, compare **all** stderr bytes with `native_failure_v1=` + one
literal from the list below + one LF (ASCII; cap at 64 bytes, reject overflow).
Emit only your own matching constant. Never forward either stream, traces,
exception text, paths or environment. No trimming, substring or regex fallback.
Any other shape, kill, timeout, spawn error, abort or missing record is an
unclassified failure at the parent. `panic` includes caught worker panics;
`unknown` covers unmapped errors. Neither is success or retry permission.

Codes describe the observed failure, not an inferred cause. In particular
`extension_rejected` can mean a late answer or a malformed problem; `b_refused`
is distinct from a local refresh failure. Worker detail refines coordinator
or B denials only. No paid-window, authority or delivery proof follows from a code.

```text
b_after_expiry b_continuity b_extension b_grant_denied b_metadata b_refresh
b_refused b_root beyond_paid_boundary booking booking_expired booking_window
bootstrap control_denied deadline decode_advancement decode_input decode_metadata
decoded_callback decrypt decrypt_denied denial_failed durable_deny epoch_admission
epoch_grant epoch_journal exhaustion expiry_denial extension extension_json
extension_late extension_rejected extension_status extension_transport ffmpeg_failed
ffmpeg_unavailable fixture fragment_identity fragment_input fragment_timeout
grant_binding grant_boundary grant_denied grant_metadata grant_stopped
grant_transport handoff_expired http_json http_status http_transport identity
lease_acquire lease_expired lease_release lease_renew lease_setup mapping_identity
mapping_rejected mapping_transport marker media_transport paid_tracks panic
permit_closed presentation_fence private_input private_state profile publisher_epoch
publisher_start queues_not_empty receipt_accounting receipt_queue receiver_lock
refusal_missing root_late root_rejected seal six_tracks tcp tls_ca unknown usage
withdrawal
```
