// Approved-design composition for the Audio page (lane A). Presentation only:
// every control, draft, ETag and Save rule stays in AudioPage. These pieces
// provide the approved hierarchy — heading + help + program loudness on top,
// desktop strip bank with a right-hand overview/master/monitor rail, and a
// phone/tablet PROGRAM summary — and say plainly where the production control
// plane has no capability (master gain/mute, headphone LISTEN/PFL).
import { useEffect, useState } from 'react';
import type { JSX, ReactNode } from 'react';
import { Trans, useLingui } from '@lingui/react/macro';

import type { AudioLoudnessState } from '../../realtime/useAudioLoudness';
import './audio-approved.css';

/** A sample older than this is stale: the readout reverts to Unknown. */
export const LOUDNESS_STALE_MS = 6000;

/** Fresh live sample, or undefined when disconnected/stalled/never received. */
function useFreshSample(
  state: AudioLoudnessState,
): AudioLoudnessState['current'] {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const id = setInterval(() => {
      setNow(Date.now());
    }, 1000);
    return (): void => {
      clearInterval(id);
    };
  }, []);
  if (state.status !== 'open' || state.receivedAt === undefined) {
    return undefined;
  }
  return now - state.receivedAt > LOUDNESS_STALE_MS
    ? undefined
    : state.current;
}

/** The single compact status line that replaces the empty "Program meters"
 * and "Program loudness" panes (outcome C, #661). The master-unavailable
 * sentence lives once, in the explanatory note beneath (audio-master-note);
 * this line is a neutral state sentence only, left-aligned on one line next
 * to the PROGRAM label inside the existing row. */
export function AudioTelemetryStatus(): JSX.Element {
  return (
    <p
      className="audio-telemetry-status text-sm text-muted-foreground"
      data-testid="audio-telemetry-status"
      aria-live="polite"
    >
      <Trans>
        Program metering and loudness appear here once audio telemetry
        arrives.
      </Trans>
    </p>
  );
}

/** The PROGRAM LOUDNESS readout: live telemetry or an honest Unknown. */
export function AudioLoudnessReadout({
  loudness,
  label,
}: {
  readonly loudness: AudioLoudnessState;
  readonly label: ReactNode;
}): JSX.Element {
  const sample = useFreshSample(loudness);
  const value = sample?.short_term;
  const momentary = sample?.momentary;
  return (
    <div className="audio-meta" data-testid="audio-loudness-readout">
      <span className="lbl">{label}</span>
      <span className="clock-mono">
        {value === undefined ? '—' : value.toFixed(1)} LUFS
      </span>
      {value === undefined ? (
        <span className="sr-only">
          {/* Same "no measured level" wording as the Program loudness panel
              (LoudnessMeterView) — one reading reported once, in one voice. */}
          {loudness.status === 'open' ? (
            <Trans>Waiting for loudness telemetry…</Trans>
          ) : (
            <Trans>Waiting for loudness telemetry (realtime offline)…</Trans>
          )}
        </span>
      ) : null}
      {momentary === undefined ? null : (
        <>
          <span className="lbl">
            <Trans>MOMENTARY</Trans>
          </span>
          <span className="clock-mono" data-testid="audio-momentary-readout">
            {momentary.toFixed(1)} LUFS
          </span>
        </>
      )}
    </div>
  );
}

/** Page root: local tokens + heading/help/loudness header + content. */
export function AudioSurface({
  sub,
  loudness,
  children,
}: {
  readonly sub: ReactNode;
  readonly loudness: AudioLoudnessState;
  readonly children: ReactNode;
}): JSX.Element {
  return (
    <div data-approved-page="audio" className="audio-surface">
      <div className="screen-head">
        <div>
          <h1>
            <Trans>Audio mixer</Trans>
          </h1>
          <p className="screen-sub">{sub}</p>
        </div>
        <AudioLoudnessReadout
          loudness={loudness}
          label={<Trans>PROGRAM LOUDNESS (short-term)</Trans>}
        />
      </div>
      {children}
    </div>
  );
}

/** Desktop: strip bank + right rail. Below xl the rail stacks after the strip. */
export function AudioMixerLayout({
  bank,
  focused,
  rail,
}: {
  readonly bank: ReactNode;
  readonly focused: ReactNode;
  readonly rail: ReactNode;
}): JSX.Element {
  return (
    <div className="mixer">
      <div className="mixer-main">
        {bank}
        {focused}
      </div>
      <aside className="master-col">{rail}</aside>
    </div>
  );
}

/** Pinned PROGRAM summary for phone/tablet (below xl). */
export function AudioPhoneMaster({
  loudness,
}: {
  readonly loudness: AudioLoudnessState;
}): JSX.Element {
  const value = useFreshSample(loudness)?.short_term;
  return (
    <div
      className="phone-master"
      data-testid="audio-phone-master"
      aria-label="PROGRAM"
    >
      <span className="lbl">
        <Trans>PROGRAM</Trans>
      </span>
      <span className="clock-mono">
        {value === undefined ? '—' : value.toFixed(1)} LUFS
      </span>
      <span className="strip-status">
        <Trans>master mute unavailable</Trans>
      </span>
    </div>
  );
}

/** The "Monitoring limitations" block — LISTEN/PFL's honest unavailable
 * statement plus the pre-fader meter note — extracted so a caller (the Audio
 * page, #661) can place it under its own disclosure instead of always
 * beside the PROGRAM row. Exact wording is unchanged from the original
 * AudioMasterRegion copy; only its placement in the DOM moves. */
export function AudioMonitoringNotes(): JSX.Element {
  return (
    <div className="mix-note">
      <h3 className="monitor-heading text-sm font-medium">
        <Trans>Monitoring limitations</Trans>
      </h3>
      <p className="monitor-line" data-testid="audio-monitor-unavailable">
        <Trans>
          LISTEN (PFL) is unavailable: it cannot solo a source here. Use a separate external
          monitor connected to the source before taking it on air. To hear the
          current on-air mix instead, use the Program player on Monitoring;
          it cannot isolate an input.
        </Trans>
      </p>
      <p>
        <Trans>
          Input meters are pre-fader presence; they do not move with the
          staged gain. PGM = include in the program bus.
        </Trans>
      </p>
    </div>
  );
}

/** Desktop master rail: the approved PROGRAM strip with NO invented master
 * gain/mute controls — the control plane has no master gain/mute — plus the
 * real program meters/loudness beneath (children). The master-unavailable
 * note now lives INSIDE this same framed PROGRAM region as the compact
 * status line (round-2 presentation fix, #661-layout2) — one frame, not
 * two; the Monitoring limitations block renders here too UNLESS the caller
 * carries it elsewhere (hideMonitoringNotes) — the Audio page collapses it
 * into a single "Monitoring and configuration notes" disclosure, off the
 * first screen, without changing its wording. */
export function AudioMasterRegion({
  children,
  hideMonitoringNotes = false,
}: {
  readonly children?: ReactNode;
  readonly hideMonitoringNotes?: boolean;
}): JSX.Element {
  const { t } = useLingui();
  const reason = t`Master gain/mute unavailable: control plane exposes only per-input gain and mute in the saved audio document`;
  return (
    <>
      {/* One framed PROGRAM constraint: the compact status line (label +
          telemetry copy adjacent, left-aligned, no wide gap) and the
          master-unavailable copy live inside the SAME frame (round-2
          presentation fix, #661-layout2) — never a second, unbordered block
          floating below it. */}
      <section
        className="strip-master"
        data-testid="audio-master-region"
        aria-labelledby="audio-master-heading"
      >
        <h2 id="audio-master-heading" className="strip-name">
          <Trans>PROGRAM</Trans>
        </h2>
        {children}
        {/* Normal-size, left-aligned, inside the PROGRAM frame — never the
            smallest text on the page and never nested inside the disabled
            strip card (round-1 presentation fix). */}
        <p className="audio-master-note text-sm text-left" data-testid="audio-master-unavailable">
          {reason}. <Trans>Adjust each included input strip to change the mix; this is not a single master control.</Trans>
        </p>
      </section>
      {hideMonitoringNotes ? null : <AudioMonitoringNotes />}
    </>
  );
}
