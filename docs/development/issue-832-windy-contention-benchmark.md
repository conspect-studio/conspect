# Issue #832: Windy step timeout and software GL benchmark

This plan measures local/off-host capture behavior only. It does not authorize contact with mda001, deployment changes, or production measurements. Do not run a soak on production.

## Question

Windy step capture uses a 15 s per-step deadline. Determine whether software GL under sustained CPU contention causes map readiness to exceed that budget, or whether the clock and tracked tile requests fail to settle for another reason.

## Prerequisites

Use an isolated non-production Linux host with the repository checkout, Node, Chromium headless shell, FFmpeg, working network access to Windy, and enough disk for temporary capture artifacts. Record OS/kernel, CPU model/core count, memory, Chromium version, FFmpeg version, Node version, git SHA, and configured GL mode. Do not record account details, page text, URLs with query data, or credentials. Use only authorized Windy credentials; do not persist browser profiles after the run.

Set `CONSPECT_WEB_BROWSER` to the headless shell, `CONSPECT_WEB_FFMPEG` to FFmpeg, and `CONSPECT_WEB_BROWSER_GL=swiftshader`. First run the existing focused capture test without CPU contention to confirm WebGL is present and the capture succeeds. Stop if WebGL is unavailable; do not count blank output as a measurement.

## Repeatable protocol

1. Run at least 20 radar step captures in an otherwise idle, non-production lane. Use the same approved view, resolution, number of radar steps, capture cadence, and account state for each run.
2. Run at least 20 more captures with sustained CPU contention for the full batch. Keep the CPU load process local to this host and record its command and worker count. Do not use a production host or a shared production resource.
3. For each run, record a pseudonymous run number, batch, git SHA, GL mode, step count, total wall time, success or failure, timeout diagnostics, expected and displayed minute, and in-flight tile request count. Do not store screenshot content, page text, credentials, or request URLs.
4. Report median, p95, maximum per-step latency, timeout count, and success count separately for idle and contention batches. Preserve raw numeric rows and the exact commands in a local artifact outside the repository. Do not present the results as production measurements.
5. Compare the two batches. Any timeout, wrong displayed minute, or unexpected in-flight count requires investigation. Keep the fail-closed behavior; never publish a partial or blank capture.

## Current local evidence

The current development container has Node v22.24.0 and FFmpeg, but no Chromium headless-shell executable. It cannot run this real Windy/WebGL protocol. Existing planner tests exercise bounded deadlines and deterministic timeout diagnostics only; they do not benchmark software GL or establish any production behavior.
