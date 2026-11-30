// A merged "live" view of one browser cast: the receiver's own report (fresh,
// 1 Hz, only with the Conspect receiver) and the engine's `GET /cast/streams/{id}`
// doc (always there: transport rung, fallbacks, receiver probe). Either side
// may be missing; every field is `null` then, never a guess.
import type { CastSnapshot } from './castController';
import { asRung, chromeVersion } from './castNerd';
import type { ReceiverNerd, RungId } from './castNerd';

export interface LiveView {
  readonly rung: RungId | null;
  readonly rungMode: 'auto' | 'locked' | null;
  readonly latencyMs: number | null;
  readonly latencyP95Ms: number | null;
  readonly rttMs: number | null;
  readonly stalled: boolean;
  readonly firstFrameMs: number | null;
  readonly nerd: ReceiverNerd | null;
  /** Rungs the receiver is avoiding (failure memory), with seconds left. */
  readonly skipped: ReadonlyMap<RungId, number>;
  readonly chrome: string | null;
  readonly kind: string | null;
  readonly build: string | null;
  /** The engine-side stream's last-report age (ms) — a stale report is not "live". */
  readonly reportAgeMs: number | null;
}

export function liveView(snapshot: CastSnapshot, nowMs: number): LiveView {
  const doc = snapshot.streamDoc;
  const transport = doc?.transport ?? null;
  const probe = doc?.receiver ?? null;
  const nerd = snapshot.report?.nerd ?? null;
  const rung = asRung(nerd?.rung ?? transport?.rung ?? null);
  const latencyMs =
    nerd?.latencyMedianMs ??
    (typeof transport?.latency_ms?.median === 'number' ? transport.latency_ms.median : null) ??
    (snapshot.report?.latencyS !== null && snapshot.report?.latencyS !== undefined ? snapshot.report.latencyS * 1000 : null);
  const skipped = new Map<RungId, number>();
  for (const entry of probe?.skip ?? []) {
    const r = asRung(entry.rung);
    if (r !== null) skipped.set(r, entry.seconds);
  }
  const reported = doc?.last_report?.received_unix_ms ?? null;
  return {
    rung,
    rungMode: nerd?.rungMode ?? null,
    latencyMs,
    latencyP95Ms: nerd?.latencyP95Ms ?? (typeof transport?.latency_ms?.p95 === 'number' ? transport.latency_ms.p95 : null),
    rttMs: nerd?.rttMs ?? null,
    stalled: transport?.stalled === true,
    firstFrameMs: typeof transport?.first_frame_ms === 'number' ? transport.first_frame_ms : null,
    nerd,
    skipped,
    chrome: nerd?.chrome ?? chromeVersion(probe?.ua),
    kind: probe?.kind ?? null,
    build: nerd?.build ?? probe?.build ?? null,
    reportAgeMs: reported === null ? null : Math.max(0, nowMs - reported),
  };
}
