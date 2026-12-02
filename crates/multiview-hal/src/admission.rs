//! Stage 1 — pure, deterministic per-engine admission evaluator
//! (design: `docs/design/gpu-resource-budgeting.md`, "Exact admission and
//! reservation" + "Acceptance gates").
//!
//! This module is a pure explanation builder: given a [`Stage`] and a
//! device's per-engine telemetry, it decides which resource *terms* that
//! stage actually needs and evaluates each against a headroom limit. It is
//! intentionally **not wired into any live call site** — [`select`][crate::select]
//! and [`planner`][crate::planner] are untouched and remain the default
//! placement policy. No GPU, no I/O, no clock: every input is a plain value
//! so the evaluator is fully deterministic and unit-testable.
//!
//! Design invariants this module encodes:
//!
//! - An admission of a stage is checked **only** against the engines that
//!   stage actually uses, plus the hard gates (VRAM, encoder-session count)
//!   that apply to every stage regardless of engine mix. A pure decode is
//!   never rejected by encoder or compute load (ADR-0018 incident; design
//!   doc "Why the incident is possible").
//! - Unknown telemetry is an explicit `None`, never a zero. [`EngineLoad`]
//!   carries `Option<f32>` per term; a `None` value for a term the stage
//!   **requires** rejects the claim (unknown is not idle) while a `None` for
//!   a term the stage **ignores** is recorded but never rejects.

use crate::capability::Stage;

/// Per-engine load snapshot for one device, each term an explicit
/// `Option<f32>` fraction of capacity in `[0.0, 1.0]`. `None` means the
/// telemetry for that term is unknown (unsupported, stale, failed probe) —
/// never a zero (design doc, "What `None` means").
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct EngineLoad {
    /// VRAM used as a fraction of usable capacity. Hard gate for every stage.
    pub vram: Option<f32>,
    /// NVENC encoder engine utilisation fraction. Required only for `Encode`.
    pub enc_util: Option<f32>,
    /// NVDEC decoder engine utilisation fraction. Required only for `Decode`.
    pub dec_util: Option<f32>,
    /// Active NVENC session count as a fraction of the session ceiling. Hard
    /// gate for every stage (a decode consults it too, per the design: "Check
    /// VRAM on all GPU admissions" plus the session gate list), though it is
    /// only ever driven up by an `Encode` admission.
    pub nvenc_sessions: Option<f32>,
    /// Effective-compute fraction. Required only for `Composite`.
    pub compute: Option<f32>,
}

/// Which resource unit a single decision term measures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TermUnit {
    /// Usable VRAM bytes, as a fraction of capacity.
    Vram,
    /// NVENC encoder engine utilisation fraction.
    EncodeUtil,
    /// NVDEC decoder engine utilisation fraction.
    DecodeUtil,
    /// Active NVENC session count as a fraction of the session ceiling.
    NvencSessions,
    /// Effective-compute utilisation fraction.
    Compute,
}

/// Whether a stage's demand vector actually includes this term (design doc
/// §"Exact admission and reservation" step 1: "Build one incremental demand
/// vector `D` from the actual backend plan").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Requirement {
    /// This stage's demand vector includes the term; it must pass to admit.
    Required,
    /// This stage's demand vector does not include the term; it is recorded
    /// for evidence but can never veto this stage (design doc: "An
    /// encode-only spike changes nothing for a pure decode").
    Ignored,
}

/// Why a term's value is `None`, or absent because ignored, for the evidence
/// record (design doc §"Evidence per decision": "sampled value or explicit
/// null+reason").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownReason {
    /// The telemetry value for this term was unknown (unsupported, stale,
    /// failed probe, out-of-window sample).
    TelemetryUnknown,
}

/// Pass/fail outcome for a single term.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TermStatus {
    /// The term's value is within the headroom limit (or ignored).
    Pass,
    /// The term's value exceeds the headroom limit, or is unknown and required.
    Fail,
}

/// One per-term decision record (design doc §"Evidence per decision": "For
/// every candidate, every term record unit, scope, required/ignored, sampled
/// value or explicit null+reason ... pass/fail").
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TermDecision {
    /// Which resource this term measures.
    pub unit: TermUnit,
    /// Whether the stage's demand vector requires or ignores this term.
    pub requirement: Requirement,
    /// The observed value, or `None` with [`unknown_reason`] set.
    pub value: Option<f32>,
    /// Why `value` is `None`, when it is.
    pub unknown_reason: Option<UnknownReason>,
    /// Pass/fail outcome for this term.
    pub status: TermStatus,
}

/// Overall admission outcome for one stage against one device snapshot.
#[derive(Debug, Clone, PartialEq)]
pub enum AdmissionDecision {
    /// All required terms passed.
    Admit,
    /// Rejected; carries every failed **required** term (design doc: "Check
    /// all reasons, even after the first failure").
    Reject {
        /// Every required term that failed (unknown or over headroom).
        failed_terms: Vec<TermDecision>,
    },
}

/// The full evidence record for one stage admission check against one
/// device: every term's decision plus the overall [`AdmissionDecision`].
#[derive(Debug, Clone, PartialEq)]
pub struct AdmissionRecord {
    /// The stage this record evaluates.
    pub stage: Stage,
    /// Every term's decision, required and ignored alike.
    pub terms: Vec<TermDecision>,
    /// The overall admit/reject outcome.
    pub decision: AdmissionDecision,
}

/// Which terms a stage's incremental demand vector `D` actually includes.
///
/// Design doc step 1: "Pure hardware decode: DEC and VRAM; encode: ENC, VRAM
/// and applicable device/domain slots; composite: compute and VRAM." VRAM
/// and the NVENC session count are hard gates checked on every stage ("Check
/// VRAM on all GPU admissions"); the session count is only ever moved by an
/// `Encode` admission but is still evaluated as a hard gate for completeness
/// and symmetry with the design's "every required dimension" language.
fn requirement_for(stage: Stage, unit: TermUnit) -> Requirement {
    use Requirement::{Ignored, Required};
    match unit {
        TermUnit::Vram | TermUnit::NvencSessions => Required,
        TermUnit::EncodeUtil => {
            if stage == Stage::Encode {
                Required
            } else {
                Ignored
            }
        }
        TermUnit::DecodeUtil => {
            if stage == Stage::Decode {
                Required
            } else {
                Ignored
            }
        }
        TermUnit::Compute => {
            if stage == Stage::Composite {
                Required
            } else {
                Ignored
            }
        }
    }
}

/// Evaluate one term: required + `None` rejects (unknown is not idle);
/// ignored + `None` is recorded, never rejects; a known value fails only if
/// it is strictly above `headroom`.
fn evaluate_term(
    unit: TermUnit,
    requirement: Requirement,
    value: Option<f32>,
    headroom: f32,
) -> TermDecision {
    use Requirement::{Ignored, Required};
    use TermStatus::{Fail, Pass};

    let (status, unknown_reason) = match (requirement, value) {
        (Required, None) => (Fail, Some(UnknownReason::TelemetryUnknown)),
        (Ignored, None) => (Pass, Some(UnknownReason::TelemetryUnknown)),
        (Required, Some(v)) => {
            if v > headroom {
                (Fail, None)
            } else {
                (Pass, None)
            }
        }
        (Ignored, Some(v)) => {
            // An ignored term is recorded but can never veto this stage,
            // even when its raw value exceeds headroom.
            let _ = v;
            (Pass, None)
        }
    };

    TermDecision {
        unit,
        requirement,
        value,
        unknown_reason,
        status,
    }
}

/// Evaluate admission of `stage` against one device's `load`, using `caps`
/// as capacity (reserved for future per-resource headroom calibration; not
/// yet differentiated per term in stage 1) and a single shared `headroom`
/// ceiling in `[0.0, 1.0]` fraction-of-capacity terms.
///
/// Pure and deterministic: no I/O, no GPU, no clock. Not wired into any live
/// call site; [`crate::select::select_device`] remains the default
/// placement policy, unchanged.
#[must_use]
pub fn evaluate_admission(stage: Stage, load: EngineLoad, headroom: f32) -> AdmissionRecord {
    let terms = [
        (TermUnit::Vram, load.vram),
        (TermUnit::EncodeUtil, load.enc_util),
        (TermUnit::DecodeUtil, load.dec_util),
        (TermUnit::NvencSessions, load.nvenc_sessions),
        (TermUnit::Compute, load.compute),
    ]
    .into_iter()
    .map(|(unit, value)| evaluate_term(unit, requirement_for(stage, unit), value, headroom))
    .collect::<Vec<_>>();

    let failed_terms: Vec<TermDecision> = terms
        .iter()
        .filter(|t| t.requirement == Requirement::Required && t.status == TermStatus::Fail)
        .copied()
        .collect();

    let decision = if failed_terms.is_empty() {
        AdmissionDecision::Admit
    } else {
        AdmissionDecision::Reject { failed_terms }
    };

    AdmissionRecord {
        stage,
        terms,
        decision,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADROOM: f32 = 0.85;

    fn load_with_vram(vram: f32) -> EngineLoad {
        EngineLoad {
            vram: Some(vram),
            enc_util: None,
            dec_util: Some(0.1),
            nvenc_sessions: Some(0.0),
            compute: None,
        }
    }

    /// A pure decode must never be rejected by encoder load alone, at any
    /// value, with decode and VRAM fixed comfortably under the limit
    /// (design doc incident: "An encode-only spike changes nothing for a
    /// pure decode"; acceptance gate `decode_never_rejected_by_encode_only_load`).
    #[test]
    fn decode_never_rejected_by_encode_only_load() {
        let mut enc = 0.0_f32;
        while enc <= 1.0 {
            let load = EngineLoad {
                vram: Some(0.5),
                enc_util: Some(enc),
                dec_util: Some(0.2),
                nvenc_sessions: Some(0.0),
                compute: Some(1.0), // compute saturated too; still ignored for Decode.
            };
            let record = evaluate_admission(Stage::Decode, load, HEADROOM);
            assert_eq!(
                record.decision,
                AdmissionDecision::Admit,
                "decode rejected at enc_util={enc}"
            );
            enc += 0.05;
        }
    }

    /// `None` for a term the stage *requires* rejects — unknown is not idle.
    #[test]
    fn unknown_required_term_rejects_not_admits() {
        let load = EngineLoad {
            vram: Some(0.1),
            enc_util: None,
            dec_util: None, // required for Decode, unknown.
            nvenc_sessions: Some(0.0),
            compute: None,
        };
        let record = evaluate_admission(Stage::Decode, load, HEADROOM);
        match record.decision {
            AdmissionDecision::Reject { failed_terms } => {
                assert!(failed_terms.iter().any(|t| t.unit == TermUnit::DecodeUtil));
            }
            AdmissionDecision::Admit => panic!("expected Reject for unknown required dec_util"),
        }
    }

    /// `None` for a term the stage *ignores* is recorded but never rejects.
    #[test]
    fn unknown_ignored_term_does_not_reject() {
        let load = EngineLoad {
            vram: Some(0.1),
            enc_util: None, // ignored for Decode, unknown.
            dec_util: Some(0.2),
            nvenc_sessions: Some(0.0),
            compute: None,
        };
        let record = evaluate_admission(Stage::Decode, load, HEADROOM);
        assert_eq!(record.decision, AdmissionDecision::Admit);
        let enc_term = record
            .terms
            .iter()
            .find(|t| t.unit == TermUnit::EncodeUtil)
            .expect("enc term present");
        assert_eq!(enc_term.requirement, Requirement::Ignored);
        assert_eq!(enc_term.value, None);
        assert_eq!(
            enc_term.unknown_reason,
            Some(UnknownReason::TelemetryUnknown)
        );
    }

    /// An `Encode` admission is rejected by its own encode-engine load when
    /// over the headroom limit.
    #[test]
    fn encode_rejected_by_encode_load() {
        let load = EngineLoad {
            vram: Some(0.1),
            enc_util: Some(0.95), // over HEADROOM.
            dec_util: None,
            nvenc_sessions: Some(0.0),
            compute: None,
        };
        let record = evaluate_admission(Stage::Encode, load, HEADROOM);
        match record.decision {
            AdmissionDecision::Reject { failed_terms } => {
                assert!(failed_terms.iter().any(|t| t.unit == TermUnit::EncodeUtil));
            }
            AdmissionDecision::Admit => panic!("expected Reject for over-limit enc_util"),
        }
    }

    /// VRAM is a hard gate on every stage: over-limit VRAM rejects Decode,
    /// Encode and Composite alike.
    #[test]
    fn vram_is_a_hard_gate_for_every_stage() {
        for stage in [Stage::Decode, Stage::Encode, Stage::Composite] {
            let load = load_with_vram(0.99); // over HEADROOM.
            let record = evaluate_admission(stage, load, HEADROOM);
            match record.decision {
                AdmissionDecision::Reject { failed_terms } => {
                    assert!(
                        failed_terms.iter().any(|t| t.unit == TermUnit::Vram),
                        "stage {stage:?} did not fail on VRAM"
                    );
                }
                AdmissionDecision::Admit => panic!("expected VRAM Reject for stage {stage:?}"),
            }
        }
    }
}
