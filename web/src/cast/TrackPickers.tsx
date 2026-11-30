// Audio and subtitle pickers as radio lists: track name, language (with its
// own name and a decorative flag), and — for audio — a live level meter when
// the receiver reports levels. Arrow keys move the choice (roving radios).
import type { JSX, KeyboardEvent } from 'react';
import { useLingui } from '@lingui/react/macro';

import { cn } from '../lib/utils';
import { SUBTITLE_STYLES } from './castController';
import type { SubtitleStyle } from './castController';
import { flagFor, languageLabel } from './castFormat';
import type { NerdLevel } from './castNerd';
import { LevelMeter } from './LevelMeter';
import type { CastTrackOption } from './castTracks';

export const OFF_ID = -1;

interface Row {
  readonly id: number;
  readonly track: CastTrackOption | null;
}

function TrackRadio({
  label,
  rows,
  active,
  disabled,
  levels,
  onPick,
}: {
  readonly label: string;
  readonly rows: readonly Row[];
  readonly active: number;
  readonly disabled: boolean;
  readonly levels?: readonly NerdLevel[];
  readonly onPick: (id: number) => void;
}): JSX.Element {
  const { t, i18n } = useLingui();
  const onKey = (event: KeyboardEvent<HTMLDivElement>): void => {
    const step = event.key === 'ArrowDown' || event.key === 'ArrowRight' ? 1 : event.key === 'ArrowUp' || event.key === 'ArrowLeft' ? -1 : 0;
    if (step === 0 || disabled) return;
    event.preventDefault();
    const index = Math.max(0, rows.findIndex((r) => r.id === active));
    const next = rows[(index + step + rows.length) % rows.length];
    if (next !== undefined) onPick(next.id);
  };
  return (
    <div role="radiogroup" aria-label={label} tabIndex={-1} className="grid gap-1" onKeyDown={onKey}>
      <p aria-hidden="true" className="text-xs font-semibold uppercase tracking-wide text-muted-foreground">{label}</p>
      {rows.map((row) => {
        const checked = row.id === active;
        const track = row.track;
        const lang = track === null ? null : languageLabel(track.language, i18n.locale);
        const flag = track === null ? null : flagFor(track.language);
        const name = track === null ? t`Off` : track.name;
        const level = levels?.find((l) => l.id === row.id);
        return (
          <div key={row.id} className="grid gap-1">
          <button
            type="button"
            role="radio"
            aria-checked={checked}
            tabIndex={checked ? 0 : -1}
            disabled={disabled}
            onClick={(): void => { onPick(row.id); }}
            className={cn(
              'grid min-h-11 grid-cols-[1.25rem_1fr] items-center gap-x-2 rounded-md border px-3 py-1.5 text-start text-sm transition-colors motion-reduce:transition-none focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring disabled:opacity-60',
              checked ? 'border-primary bg-primary/15 font-semibold' : 'hover:bg-muted',
            )}
          >
            <span aria-hidden="true" className="text-sm font-bold">{checked ? '✓' : ''}</span>
            <span className="min-w-0">
              <span className="flex flex-wrap items-baseline gap-x-2" lang="" dir="auto">
                {flag !== null ? <span aria-hidden="true">{flag}</span> : null}
                <span>{name}</span>
                {lang !== null && lang !== name ? <span className="text-xs text-muted-foreground">{lang}</span> : null}
              </span>
            </span>
          </button>
          {levels !== undefined && level !== undefined ? <div className="px-3"><LevelMeter level={level} label={t`Level: ${name}`} /></div> : null}
          </div>
        );
      })}
    </div>
  );
}

export function AudioPicker({ tracks, active, disabled, levels, onPick }: {
  readonly tracks: readonly CastTrackOption[];
  readonly active: number | null;
  readonly disabled: boolean;
  readonly levels?: readonly NerdLevel[];
  readonly onPick: (id: number) => void;
}): JSX.Element {
  const { t } = useLingui();
  return (
    <TrackRadio
      label={t`Audio`}
      rows={tracks.map((track) => ({ id: track.id, track }))}
      active={active ?? tracks[0]?.id ?? OFF_ID}
      disabled={disabled}
      {...(levels !== undefined ? { levels } : {})}
      onPick={onPick}
    />
  );
}

export function SubtitlePicker({ tracks, active, disabled, style, onPick, onStyle }: {
  readonly tracks: readonly CastTrackOption[];
  readonly active: number | null;
  readonly disabled: boolean;
  readonly style: SubtitleStyle;
  readonly onPick: (id: number | null) => void;
  readonly onStyle: (style: SubtitleStyle) => void;
}): JSX.Element {
  const { t } = useLingui();
  const names: Readonly<Record<SubtitleStyle, string>> = {
    default: t`TV default`,
    large: t`Large`,
    contrast: t`High contrast`,
    box: t`Dark box`,
  };
  return (
    <div className="grid gap-2">
      <TrackRadio
        label={t`Subtitles`}
        rows={[{ id: OFF_ID, track: null }, ...tracks.map((track) => ({ id: track.id, track }))]}
        active={active ?? OFF_ID}
        disabled={disabled}
        onPick={(id): void => { onPick(id === OFF_ID ? null : id); }}
      />
      {active !== null ? (
        <div role="radiogroup" aria-label={t`Subtitle style`} className="flex flex-wrap gap-1">
          {SUBTITLE_STYLES.map((s) => (
            <button
              key={s}
              type="button"
              role="radio"
              aria-checked={s === style}
              onClick={(): void => { onStyle(s); }}
              className={cn(
                'min-h-11 rounded-md border px-3 text-xs font-medium focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring',
                s === style ? 'border-primary bg-primary/15 font-semibold' : 'hover:bg-muted',
              )}
            >
              {s === style ? <span aria-hidden="true">✓ </span> : null}{names[s]}
            </button>
          ))}
        </div>
      ) : null}
    </div>
  );
}
