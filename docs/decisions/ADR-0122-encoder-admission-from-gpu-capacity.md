# ADR-0122: Admit a routed encode from GPU capacity, not a fixed count

- **Status:** Accepted. Amends [ADR-0108](ADR-0108-output-routing-matrix.md) decision 8.
- **Class:** R3. The change touches the output-clock admit path. Invariant #1 and invariant #10 stay.
- **Issue:** [#1093](https://github.com/conspect-studio/conspect/issues/1093).
- **Date:** 2026-12-25.

## Context

A cast of a picture that is not already on a bus returns HTTP 409 `refused:capacity` while both GPUs have free encoder time. On mda001 (2026-12-25) the two startup pictures belong to one caller, `system:boot`. `OutputRouter::has_capacity` refuses the next caller because that caller holds `max_per_principal` (the constant 2), or because live keys plus opens reach `max_encoders` (the constant 6). The plan counts only the global 6, so it says the take fits. The open then never runs, and `live_encode_fits` never reads the card.

ADR-0108 decision 8 admits a new encoder against probed free NVENC sessions. The constant 6 is only a backup under an old driver cap of 12. Current drivers report no cap. The config file has no field for either constant. The output clock must not call NVML, must not block on the GPU, and must not block on a client.

## Decision

1. The take decision on the output clock does not use the constants 6 or 2. `has_capacity`, set admission, the passthrough principal check, and the open-thread slot reserve no longer refuse because of them. A second caller is not blocked while encoder slots are free. `OPEN_QUEUE` (4) stays: a full open queue is still a capacity refusal, and it is still a `try_send` on the clock.
2. One encode is still shared by every output on the same picture, format and settings. A cast of a picture that is already encoded is still +0 encoders and still succeeds. An adoption of a lingering key is the same +0: it does not open an encoder, so it is not refused for a caller count.
3. The open stays on the `routing-open` thread. Under `feature = "gpu"` that thread calls `live_encode_fits` / `check_live_encoder` for free memory, then opens the encoder. The driver's answer is the capacity decision. FFmpeg maps `NV_ENC_ERR_OUT_OF_MEMORY` to `Cannot allocate memory` and `NV_ENC_ERR_NO_ENCODE_DEVICE` to `Generic error in an external library`. Either string is a capacity refusal, for a live encode, a reformat, and a passthrough slate bake. The operator text is: "This output needs its own encoder and the GPU has no free encoder." The text does not say "N of 6". An open that fails for any other reason stays `encoder-not-ready`.
4. The plan reads the latest `SystemMetrics` GPU sample, which the metrics task already published. It does not add an NVML call, and it does not run on the clock. A new encode does not fit when every sampled GPU that reports sessions is at a known `encoder_session_ceiling`. Current drivers report no session ceiling (`nvmlDeviceGetEncoderCapacity` is a percentage, not a count), so the plan admits, and the open in decision 3 is the refusal. No ceiling is invented. In a GPU-free build there is no sample: the plan admits, and the open result stands.
5. `sessions_in_use` and `sessions_max` stay in the readback for operators. They are not the admit decision. `sessions_max` is the sampled ceiling when one is known, and is absent when the driver reports none.

## Consequences

A take of a new picture is admitted while the open queue has room, including when one caller already holds both startup pictures. The GPU refusal, when it happens, happens on the open thread and comes back as `refused:capacity` with the GPU sentence. The clock path stays wait-free: one `try_send`, one `try_recv`, no NVML, no client. `cargo check --workspace` with no native deps and no GPU stays green because the sample read is behind the same data the metrics task already publishes, and a missing sample admits.

## Recovery

This note does not deploy. After merge, the production point is a version tag and a GitHub release of the merged commit, then that commit built and checked on mda001 per [the production runbook](../runbooks/production-deploy-and-rollback.md). On mda001, a cast of a picture that is not on a bus returns 201 while the GPU encoder has room, and both office outputs stay on their pictures. Roll back by the runbook: keep the previous binary, and do not change the live config for this fix.
