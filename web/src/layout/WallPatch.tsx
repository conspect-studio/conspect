import { useState, type JSX } from 'react';
import { Trans, useLingui } from '@lingui/react/macro';
import type { BusEntry } from '../api/buses';
import { useJpegStill } from '../preview/useJpegPreview';
import type { CellModel, LayoutModel } from './model';

// A poll can start an idle input. Bound the number of simultaneous leases
// independently of wall size and share one object URL across placements.
function useInputStill(id: string | undefined) {
  const frame = useJpegStill(id ? `/api/v1/preview/inputs/${encodeURIComponent(id)}.jpg` : '', 2000, Boolean(id));
  return frame.state === 'fresh' && !frame.requestFailed ? frame.url : undefined;
}

/** A wiring diagram, never a claim about which pixels are on air. Physical
 * coordinates remain left-to-right even when the operator locale is RTL. */
export function WallPatch({ model, delays, choices, filtered, original, bindings, busy, assign }: {
  model: LayoutModel;
  delays: ReadonlyMap<string, unknown>;
  choices: ReadonlyMap<string, BusEntry>;
  filtered: readonly [string, BusEntry][];
  original: Readonly<Record<string, string>>;
  bindings: Readonly<Record<string, string>>;
  busy: boolean;
  assign: (id: string, key: string) => void;
}): JSX.Element {
  const { t } = useLingui();
  const [focus, setFocus] = useState<string>();
  const [preview, setPreview] = useState(false);
  const input = (id: string): string | undefined => {
    if (!preview || delays.get(id)) return undefined;
    const address = choices.get(bindings[id] ?? '')?.address;
    return address?.producer.kind === 'source' && address.node === 'local' && address.plane === 'video'
      && address.track == null && (address.tap?.stage ?? 'auto') === 'auto' ? address.producer.id : undefined;
  };
  const inputs = [...new Set(model.cells.map(cell => input(cell.id)).filter((id): id is string => Boolean(id)))];
  const stills = [useInputStill(inputs[0]), useInputStill(inputs[1]), useInputStill(inputs[2]), useInputStill(inputs[3])];
  const active = model.cells.find(cell => cell.id === focus && !delays.get(cell.id));
  const name = active ? active.label || active.id : '';
  const source = (cell: CellModel, key: string | undefined): string => {
    if (delays.get(cell.id)) return t`Delayed return`;
    if (!key) return t`Unbound`;
    if (key === 'inline') return t`Inline source`;
    return choices.get(key)?.label ?? (key === original[cell.id] ? cell.sourceId : undefined) ?? t`Bus unavailable`;
  };
  const changed = (id: string): boolean => (original[id] ?? '') !== (bindings[id] ?? '');
  const { width, height } = model.canvas;
  return <section className="min-w-0 space-y-3">
    <div className="flex flex-wrap justify-between gap-2 text-sm">
      <h3 className="font-semibold"><Trans>Cell map</Trans> · <bdi>{model.name}</bdi></h3>
      <label className="flex items-center gap-2"><input type="checkbox" checked={preview} onChange={event => { setPreview(event.target.checked); }} /><Trans>Show input stills</Trans></label>
      <span className="text-muted-foreground">{width} × {height}</span>
    </div>
    <p className="text-xs text-muted-foreground"><Trans>Stills refresh every 2 seconds for the first four distinct inputs. This can start idle sources. Pictures may be held and do not confirm output.</Trans></p>
    <div className="relative isolate mx-auto w-full overflow-hidden rounded-md bg-black" style={{ aspectRatio: `${String(width)} / ${String(height)}`, maxWidth: `${String(Math.max(1, width / height) * 46)}vh` }}>
      {model.cells.map((cell, index) => {
        const { id, rect } = cell;
        const selected = active?.id === id;
        const label = cell.label || id;
        const value = source(cell, bindings[id]);
        const sourceId = input(id);
        const slot = sourceId ? inputs.indexOf(sourceId) : -1;
        const picture = stills[slot];
        return <button type="button" key={id} aria-pressed={selected} aria-label={t`Select cell ${label}: ${value}`}
          disabled={busy || Boolean(delays.get(id))} onClick={() => { setFocus(id); }}
          style={{ left: `${String(rect.x * 100)}%`, top: `${String(rect.y * 100)}%`, width: `${String(rect.w * 100)}%`, height: `${String(rect.h * 100)}%`, zIndex: cell.z, transform: `rotate(${String(cell.rotation)}deg)` }}
          className={`absolute flex flex-col items-center justify-center overflow-hidden border-2 px-1 text-center focus-visible:outline-2 focus-visible:-outline-offset-4 focus-visible:outline-white ${selected ? 'border-sky-400 bg-sky-950' : 'border-black bg-slate-900 enabled:hover:border-slate-500'}`}>
          {picture && <img key={picture} src={picture} alt="" draggable={false} className="absolute inset-0 size-full object-contain" />}
          {picture && <span className="absolute start-1 top-1 rounded bg-black/90 px-2 py-1 text-xs font-semibold text-white"><Trans>Input still · not output</Trans></span>}
          <span className={`flex w-full flex-col items-center ${picture ? 'absolute inset-x-0 bottom-0 bg-black/85 py-1' : ''}`}>
          <span className="text-xs font-medium tracking-wide text-slate-300">{String(index + 1).padStart(2, '0')} · {label}</span>
          {changed(id) && original[id] && <span className="text-sm text-slate-300 line-through">{source(cell, original[id])}</span>}
          <span className={`max-w-full truncate text-base font-bold ${changed(id) ? 'text-amber-300' : 'text-white'}`}>{value}</span>
          {sourceId && !picture && <span className="text-xs text-slate-300">{slot >= stills.length ? t`Preview limit` : t`No current still`}</span>}
          </span>
        </button>;
      })}
    </div>
    {!active ? <p className="text-sm text-muted-foreground"><Trans>Select a cell, then choose its source. The map shows assignments, not live pictures.</Trans></p> : <>
      <div className="flex flex-wrap items-center justify-between gap-2 text-sm">
        <h4><Trans>Source for <bdi>{name}</bdi></Trans></h4>
        {changed(active.id) && <button type="button" className="min-h-10 underline" disabled={busy} onClick={() => { assign(active.id, original[active.id] ?? ''); }}><Trans>Undo change to {name}</Trans></button>}
      </div>
      <div className="grid max-h-44 grid-cols-2 gap-2 overflow-y-auto sm:grid-cols-3">
        {filtered.map(([key, bus]) => <button type="button" key={key} disabled={busy} aria-pressed={bindings[active.id] === key}
          aria-label={t`Assign ${bus.label} to ${name}`} onClick={() => { assign(active.id, key); }}
          className="min-h-12 rounded border border-slate-600 bg-slate-900 p-2 text-sm text-white hover:border-sky-400 aria-pressed:border-sky-400 aria-pressed:bg-sky-950">
          <bdi>{bus.label}</bdi><small className="block break-all text-slate-300">{bus.address.producer.kind === 'source' ? bus.address.producer.id : bus.address.producer.kind}</small>
        </button>)}
        <button type="button" className="min-h-12 rounded border text-sm" disabled={busy} onClick={() => { assign(active.id, ''); }}><Trans>Clear cell</Trans></button>
      </div>
    </>}
  </section>;
}
