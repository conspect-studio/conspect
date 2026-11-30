// A horizontal level meter for one audio track (dBFS, -60..0). Fill + a numeric
// readout carry the value (not colour alone); the peak is a tick. Updates are
// plain width changes (no animation), so reduced-motion users lose nothing.
import type { JSX } from 'react';

import { dbToFill } from './castNerd';
import type { NerdLevel } from './castNerd';

export function LevelMeter({ level, label }: { readonly level: NerdLevel | undefined; readonly label: string }): JSX.Element {
  const rms = level?.rmsDb ?? level?.peakDb ?? null;
  const peak = level?.peakDb ?? null;
  const hot = peak !== null && peak > -3;
  return (
    <div
      role="meter"
      aria-label={label}
      aria-valuemin={-60}
      aria-valuemax={0}
      aria-valuenow={rms === null ? -60 : Math.round(rms)}
      aria-valuetext={rms === null ? '—' : `${String(Math.round(rms))} dB`}
      className="flex items-center gap-2"
    >
      <div className="relative h-2 w-full min-w-16 overflow-hidden rounded-full bg-muted">
        <div className={`h-full ${hot ? 'bg-status-nosignal' : 'bg-status-live'}`} style={{ width: `${String(Math.round(dbToFill(rms) * 100))}%` }} />
        <div aria-hidden="true" className="absolute top-0 h-full w-px bg-background/60" style={{ insetInlineStart: '80%' }} />
        <div aria-hidden="true" className="absolute top-0 h-full w-px bg-background/60" style={{ insetInlineStart: '90%' }} />
        {peak !== null ? <div className="absolute top-0 h-full w-0.5 bg-foreground" style={{ insetInlineStart: `${String(Math.round(dbToFill(peak) * 100))}%` }} /> : null}
      </div>
      <span className="w-14 shrink-0 text-end font-mono text-xs tabular-nums text-muted-foreground">
        {rms === null ? '—' : `${String(Math.round(rms))} dB`}
      </span>
    </div>
  );
}
