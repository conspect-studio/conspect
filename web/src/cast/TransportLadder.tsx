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
  const describe = (rung: RungId): string => {
    const skip = live.skipped.get(rung);
    if (rung === live.rung) return t`${rungName(rung)}: playing now`;
    return skip === undefined ? t`${rungName(rung)}: available` : t`${rungName(rung)}: skipped for ${skip} s after a failure`;
  };
  return (
    <div className="grid gap-2" data-testid="transport-ladder">
      <div className="flex flex-wrap items-center gap-2 text-sm">
        <span className="font-medium">{t`Transport`}</span>
        <span className="text-muted-foreground">
          {live.rung === null ? t`Not reported yet` : live.rungMode === 'locked' ? t`${rungName(live.rung)} (locked)` : t`${rungName(live.rung)} (auto)`}
        </span>
      </div>
      <ol className="flex flex-wrap items-stretch gap-1" aria-label={t`Transport rungs, lowest latency first`}>
        {RUNGS.map((rung) => {
          const active = rung === live.rung;
          const skip = live.skipped.get(rung);
          return (
            <li
              key={rung}
              aria-current={active ? 'true' : undefined}
              aria-label={describe(rung)}
              className={cn(
                'flex min-w-16 flex-col items-center rounded-md border px-3 py-1.5 text-xs font-semibold transition-colors motion-reduce:transition-none',
                active ? 'border-status-live bg-status-live/15 text-foreground' : 'text-muted-foreground',
                skip !== undefined && !active && 'border-dashed line-through decoration-1',
              )}
            >
              <span aria-hidden="true">{active ? '● ' : '○ '}{NAMES[rung]}</span>
              {skip !== undefined && !active ? <span aria-hidden="true" className="text-[10px] font-normal no-underline">{skip} s</span> : null}
            </li>
          );
        })}
      </ol>
      {canOverride ? (
        <div role="radiogroup" aria-label={t`Transport override`} className="flex flex-wrap gap-1">
          {(['auto', ...RUNGS] as const).map((option) => {
            const checked = option === value;
            const label = option === 'auto' ? t`Auto` : t`Lock ${NAMES[option]}`;
            return (
              <button
                key={option}
                type="button"
                role="radio"
                aria-checked={checked}
                className={cn(
                  'min-h-11 rounded-md border px-3 text-xs font-medium focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring',
                  checked ? 'border-primary bg-primary text-primary-foreground' : 'bg-background hover:bg-muted',
                )}
                onClick={(): void => {
                  onSelect(option === 'auto' ? null : option);
                }}
              >
                {label}
              </button>
            );
          })}
        </div>
      ) : (
        <p className="text-xs text-muted-foreground">{t`Manual rung lock needs the latest TV receiver; the TV chooses automatically.`}</p>
      )}
    </div>
  );
}
