//! Closed wire vocabulary for the joined proof. Never format an input or panic payload.
use std::sync::{
    atomic::{AtomicBool, Ordering},
    OnceLock,
};

static CLOSED: AtomicBool = AtomicBool::new(false);
static PANICKED: AtomicBool = AtomicBool::new(false);
// One connected proof per process. Preserve failures hidden behind the coordinator's
// deny bit without recording a normal boundary, transient retry or expected withdrawal.
static CONTROL: OnceLock<&'static str> = OnceLock::new();

static B_DENIAL: OnceLock<&'static str> = OnceLock::new();
static CALLBACK: OnceLock<&'static str> = OnceLock::new();

// Freeze the detail at the failing callback, before teardown can add a
// different control failure. Never turn a failed fence into a dropped frame.
pub fn decoded_failure(index: usize, error: &conspect_media_crypto::Error) -> &'static str {
    if enabled() {
        let _ = CALLBACK.set(callback_code(
            index,
            error,
            CONTROL.get().copied(),
            B_DENIAL.get().copied(),
        ));
    }
    "decoded callback"
}

fn callback_code(
    index: usize,
    error: &conspect_media_crypto::Error,
    control: Option<&str>,
    b: Option<&str>,
) -> &'static str {
    use conspect_media_crypto::Error::{Capacity, Denied, Expired};
    match (index, error) {
        (0, Expired) => "decoded_a_expired",
        (1, Expired) => "decoded_b_expired",
        (0, Denied) => "decoded_a_denied",
        (1, Denied) => match (control, b) {
            (Some(_), None) => classify("control coordinator denied", control),
            (None, Some(reason)) => b_denial(reason),
            // Neither worker or both workers reported: don't infer a cause.
            _ => "decoded_b_denied",
        },
        (_, Capacity) => "decoded_capacity",
        _ => "decoded_callback",
    }
}

fn b_denial(reason: &str) -> &'static str {
    match reason {
        "refresh" => "b_refresh",
        "canonical root rejected" => "b_root",
        "grant metadata rejected" | "grant JSON" | "grant expiry" => "b_metadata",
        "grant denied" => "b_refused",
        _ => "b_grant_denied",
    }
}

pub(crate) fn record_b(reason: &'static str) {
    if enabled() {
        let _ = B_DENIAL.set(reason);
    }
}

pub fn enabled() -> bool {
    CLOSED.load(Ordering::Relaxed)
}

pub fn install() {
    CLOSED.store(true, Ordering::Relaxed);
    std::panic::set_hook(Box::new(|_| PANICKED.store(true, Ordering::Release)));
}

pub(crate) fn record_control(reason: &'static str) {
    if enabled() {
        let _ = CONTROL.set(reason);
    }
}

pub fn outcome(result: std::thread::Result<Result<(), &'static str>>) -> Option<&'static str> {
    if PANICKED.load(Ordering::Acquire) || result.is_err() {
        return Some("panic");
    }
    let reason = result.ok()?.err()?;
    if reason == "decoded callback" {
        return Some(CALLBACK.get().copied().unwrap_or("decoded_callback"));
    }
    if reason == "receiver B grant denied" {
        if let Some(cause) = B_DENIAL.get() {
            return Some(b_denial(cause));
        }
    }
    Some(classify(reason, CONTROL.get().copied()))
}

fn classify(reason: &str, control: Option<&str>) -> &'static str {
    match reason {
        "usage: --bootstrap MANIFEST --marker MARKER --expected EXPECTED --scenario release|withdraw|exhaustion|credit-cutoff" | "scenario" => "usage",
        "private parent rejected" | "private file boundary rejected" | "private file unavailable" | "private JSON invalid" => "private_input",
        "private workdir" | "private workdir mode" | "durable state directory" | "private durable state required" => "private_state",
        "CA" | "TLS CA" => "tls_ca",
        "storyId" | "credential rejected" | "bootstrap schema rejected" | "required text missing" | "opaque id rejected" | "origin rejected" | "random unavailable" | "clock invalid" => "bootstrap",
        "profile cause rejected" | "profile detail rejected" | "profile extension reserve rejected" | "profile funding must be decimal text" | "profile funding pair rejected" | "profile funding rejected" | "profile integer rejected" | "profile name rejected" | "profile window rejected" | "credit-cutoff requires funded-expiry profile exclusively" => "profile",
        "HTTP transport rejected" => "http_transport",
        "HTTP status rejected" => "http_status",
        "HTTP JSON rejected" => "http_json",
        "publisher ids" | "lease configuration" | "provider configuration" | "no lease" | "no provider" | "lease lock" | "lease already acquired" => "lease_setup",
        "lease acquire" => "lease_acquire",
        "lease renewal" => "lease_renew",
        "lease release" => "lease_release",
        "lease expired" => "lease_expired",
        "booking expired" => "booking_expired",
        "booking expiry missing" | "booking expiry absent" | "booking creation missing" | "booking expiry rejected" => "booking_window",
        "booking URL rejected" | "aliased bookings" | "already booked" | "booking count" | "booking lock" | "booking reference binding rejected" | "no booking" | "no bookings" | "not booked" | "booking still live" | "takeover wait exceeded" => "booking",
        "mapping grant rejected" => "mapping_rejected",
        "mapping grant transport" => "mapping_transport",
        "publisher mapping absent or invalid" | "publisher mapping noncanonical" | "publisher mapping width" | "expected mapping not validated" | "expected publisher mapping mismatch" => "mapping_identity",
        "marker JSON" | "marker creation rejected" | "marker write failed" => "marker",
        "expected fragment timeout" => "fragment_timeout",
        "expected fragment inaccessible" => "fragment_input",
        "expected booking mismatch" | "expected identity rejected" | "expected kind rejected" => "fragment_identity",
        "credit-cutoff: booking A paid window elapsed during fragment handoff" => "handoff_expired",
        "verification key" | "identity canonical" | "identity encoding" | "identity missing" | "identity size" => "identity",
        "canonical root rejected" => "root_rejected",
        conspect_media_crypto::bootstrap::ROOT_EXPIRED_IN_TRANSIT => "root_late",
        "authority publisher" => "publisher_start",
        "epoch authority publisher" => "publisher_epoch",
        "epoch journal" => "epoch_journal",
        "epoch admission for sealing not reached" => "epoch_admission",
        "seal lease/epoch" => "seal",
        "grant near boundary" => "grant_boundary",
        "grant denied" => "grant_denied",
        "grant worker stopped" => "grant_stopped",
        "grant transport" => "grant_transport",
        "grant expiry" | "grant JSON" | "grant metadata rejected" => "grant_metadata",
        "signed independent binding" => "grant_binding",
        "receiver B grant denied" => "b_grant_denied",
        "control coordinator denied" | "current epoch grant unavailable" => match control {
            Some("credit extension missed window") => "extension_late",
            Some("credit extension problem rejected") => "extension_rejected",
            Some("HTTP transport rejected") => "extension_transport",
            Some("HTTP status rejected") => "extension_status",
            Some("HTTP JSON rejected") => "extension_json",
            Some("lease renewal") => "lease_renew",
            Some("extension B") => "b_extension",
            Some("permit") => "permit_closed",
            Some(_) => "extension",
            None if reason == "current epoch grant unavailable" => "epoch_grant",
            None => "control_denied",
        },
        "credit extension missed window" => "extension_late",
        "credit extension problem rejected" => "extension_rejected",
        "extension lock" => "extension",
        "early credit refusal missing" => "refusal_missing",
        "expired grant must return 404" => "expiry_denial",
        "expiry queues not empty" | "pending media after deny" => "queues_not_empty",
        "expiry durable deny" | "durable deny" | "second durable deny" | "exhaustion durable deny" => "durable_deny",
        "authority failed to deny" | "denied receiver decrypted" => "denial_failed",
        "exhaustion failed to deny" | "decoded receipt exhaustion timeout" => "exhaustion",
        "withdrawal did not deny second taker" | "withdrawal did not revoke the publisher lease" | "publisher lease ended for a reason other than the withdrawal 404" => "withdrawal",
        "TCP accept" | "TCP bound" | "TCP connect" | "TCP listen" | "TCP read" | "TCP size" | "TCP timeout" | "TCP write" => "tcp",
        "subscribe" | "group" | "group EOF" | "group timeout" | "frame" | "frame EOF" | "hang decode" | "media runtime" => "media_transport",
        "receiver lock" => "receiver_lock",
        "decrypt" => "decrypt",
        "decrypt denied" => "decrypt_denied",
        "FFmpeg command failed" => "ffmpeg_failed",
        "FFmpeg command unavailable" => "ffmpeg_unavailable",
        "fixture access units" | "fixture read" | "media path" | "packet bounds" | "packet fields" | "packet overflow" | "packet position" | "packet probe UTF8" | "packet size" => "fixture",
        "decode input write" | "decode path" => "decode_input",
        "decoded timestamp" | "decoded height missing" | "decoded width missing" | "decoded rational fps missing" => "decode_metadata",
        "insufficient advancing decoded frames" => "decode_advancement",
        "decoded callback" => "decoded_callback",
        "decoded media beyond paid boundary" => "beyond_paid_boundary",
        "presentation fence" => "presentation_fence",
        "six-track decode evidence" => "six_tracks",
        "paid-window six-track decode evidence missing" => "paid_tracks",
        "second receiver did not advance after paid expiry" => "b_after_expiry",
        "second receiver did not continue" => "b_continuity",
        "durable receipt queue" | "pending receipt" | "receipt entropy" | "receipt sequence" | "receipt spool" => "receipt_queue",
        "charged delta" | "charged total" | "reserved balance" | "receipt acknowledge" | "receipt acknowledgement identity" => "receipt_accounting",
        "scenario deadline" => "deadline",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_keeps_receiver_and_fence_failure_distinct() {
        use conspect_media_crypto::Error::{Capacity, Denied, Expired, Invalid};
        for (i, error, control, b, expected) in [
            (0, Expired, None, None, "decoded_a_expired"),
            (
                1,
                Expired,
                Some("permit"),
                Some("refresh"),
                "decoded_b_expired",
            ),
            (0, Denied, None, Some("refresh"), "decoded_a_denied"),
            (1, Denied, None, None, "decoded_b_denied"),
            (1, Denied, None, Some("grant denied"), "b_refused"),
            (1, Denied, None, Some("refresh"), "b_refresh"),
            (1, Denied, Some("permit"), None, "permit_closed"),
            (1, Denied, Some("extension B"), None, "b_extension"),
            (
                1,
                Denied,
                Some("permit"),
                Some("refresh"),
                "decoded_b_denied",
            ),
            (0, Capacity, None, None, "decoded_capacity"),
            (1, Invalid, None, None, "decoded_callback"),
        ] {
            let code = callback_code(i, &error, control, b);
            assert_eq!(code, expected);
            assert!(include_str!("../FAILURE-V1.md")
                .split_whitespace()
                .any(|s| s == code));
            assert!(format!("native_failure_v1={code}\n").len() <= 64);
        }
    }

    #[test]
    fn closed_codes_do_not_interpolate_inputs() {
        for (reason, expected) in [
            ("HTTP transport rejected", "http_transport"),
            ("grant metadata rejected", "grant_metadata"),
            (
                "second receiver did not advance after paid expiry",
                "b_after_expiry",
            ),
            (
                "insufficient advancing decoded frames",
                "decode_advancement",
            ),
            ("grant denied\nnative_failure_v1=deadline", "unknown"),
            ("private-canary", "unknown"),
        ] {
            assert_eq!(classify(reason, None), expected);
        }
        assert_eq!(
            classify(
                "control coordinator denied",
                Some("credit extension problem rejected")
            ),
            "extension_rejected"
        );
        assert_eq!(
            classify("current epoch grant unavailable", Some("extension B")),
            "b_extension"
        );
        assert_eq!(outcome(Err(Box::new("private panic"))), Some("panic"));
        assert_eq!(outcome(Ok(Err("storyId"))), Some("bootstrap"));
        assert_eq!(outcome(Ok(Ok(()))), None);
    }
}
