// The transport rung indicator (SRT → MoQ → WebRTC → HLS, lowest latency first)
// with the manual override: Auto or lock one rung. The active rung is shown by
// text + shape (a filled marker), never colour alone. The lock control is only
// offered when the receiver echoes `rung_mode` (it understands the command).
import type { JSX } from 'react';
import { useLingui } from '@lingui/react/macro';

import { cn } from '../lib/utils';
import { RUNGS } from './castNerd';
import type { RungId } from './castNerd';
import type { LiveView } from './castLive';

import { NAMES, rungName } from './castFormat';

export function TransportLadder({
  live,
  onSelect,
}: {
  readonly live: LiveView;
  /** `null` = Auto; a rung = lock it. */
  readonly onSelect: (rung: RungId | null) => void;
}): JSX.Element {
  const { t } = useLingui();
  const canOverride = live.rungMode !== null;
  const value: RungId | 'auto' = live.rungMode === 'locked' && live.rung !== null ? live.rung : 'auto';
  return (
    <div className="grid gap-2" data-testid="transport-ladder">
      <div className="flex flex-wrap items-center gap-2 text-sm">
        <span className="font-medium">{t`Transport`}</span>
        <span className="text-muted-foreground">
          {live.rung === null ? t`Not reported yet` : live.rungMode === 'locked' ? t`${rungName(live.rung)} (locked)` : t`${rungName(live.rung)} (auto)`}
        </span>
      </div>
      {canOverride ? (
        <div
          role="radiogroup"
          aria-label={t`Transport: auto or lock one rung`}
          tabIndex={-1}
          className="flex flex-wrap gap-1"
          onKeyDown={(event): void => {
            const step = event.key === 'ArrowRight' || event.key === 'ArrowDown' ? 1 : event.key === 'ArrowLeft' || event.key === 'ArrowUp' ? -1 : 0;
            if (step === 0) return;
            event.preventDefault();
            const all: readonly (RungId | 'auto')[] = ['auto', ...RUNGS];
            const next = all[(all.indexOf(value) + step + all.length) % all.length];
            if (next !== undefined) onSelect(next === 'auto' ? null : next);
          }}
        >
          {(['auto', ...RUNGS] as const).map((option) => {
            const checked = option === value;
            const isLive = option !== 'auto' && option === live.rung;
            const name = option === 'auto' ? t`Auto` : (NAMES[option] ?? option);
            return (
              <button
                key={option}
                type="button"
                role="radio"
                aria-checked={checked}
                tabIndex={checked ? 0 : -1}
                onClick={(): void => { onSelect(option === 'auto' ? null : option); }}
                className={cn(
                  'inline-flex min-h-11 min-w-14 items-center justify-center gap-1 rounded-md border px-3 text-sm font-medium transition-colors motion-reduce:transition-none focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring',
                  checked ? 'border-primary bg-primary/15' : 'hover:bg-muted',
                  isLive && 'border-status-live',
                )}
              >
                {checked ? <span aria-hidden="true">✓</span> : null}
                {name}
                {isLive ? <span aria-hidden="true" className="text-status-live"> ●</span> : null}
                {isLive ? <span className="sr-only">{t`playing now`}</span> : null}
                {option !== 'auto' && live.skipped.has(option) ? <span className="text-xs text-muted-foreground">{live.skipped.get(option)} s</span> : null}
              </button>
            );
          })}
        </div>
      ) : (
        <ol className="flex flex-wrap items-stretch gap-1" aria-label={t`Transport rungs, lowest latency first`}>
          {RUNGS.map((rung) => {
            const active = rung === live.rung;
            return (
              <li key={rung} aria-current={active ? 'true' : undefined} className={cn('flex min-h-9 min-w-16 items-center justify-center gap-1 rounded-md border px-3 text-sm font-medium', active ? 'border-status-live bg-status-live/15' : 'text-muted-foreground')}>
                {active ? <span aria-hidden="true">● </span> : null}{NAMES[rung]}{active ? <span className="sr-only">{t`playing now`}</span> : null}
              </li>
            );
          })}
        </ol>
      )}
      {canOverride ? null : <p className="text-sm text-muted-foreground">{t`Manual rung lock needs the latest TV receiver; the TV chooses automatically.`}</p>}
    </div>
  );
}
