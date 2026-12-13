import { useEffect, useRef, useState } from 'react';
import type { JSX } from 'react';
import { Trans, useLingui } from '@lingui/react/macro';
import { getStoredToken, subscribeStoredToken } from '../api/token';
import { Button } from '../components/ui/button';
import { Input } from '../components/ui/input';
import type { Destination } from './route';
import { watch } from './watch';
import type { Observation } from './watch';

export function VisualRouting({ inputs }: { inputs: readonly string[] }): JSX.Element {
  const [open, setOpen] = useState(false);
  return <details className="rounded-lg border p-4" onToggle={e => { setOpen(e.currentTarget.open); }}>
    <summary className="cursor-pointer font-semibold"><Trans>Visual routing</Trans></summary>
    {open && <RulePanel inputs={inputs} />}
  </details>;
}

function RulePanel({ inputs }: { inputs: readonly string[] }): JSX.Element {
  const { t } = useLingui();
  const [sources, setSources] = useState<string[]>([]);
  const [phrase, setPhrase] = useState('Breaking News');
  const [seconds, setSeconds] = useState(3);
  const [top, setTop] = useState(65);
  const [height, setHeight] = useState(35);
  const [kind, setKind] = useState<Destination['kind']>('layout');
  const [layout, setLayout] = useState('NewsOne');
  const [cell, setCell] = useState(1);
  const [mode, setMode] = useState<'observe' | 'armed' | undefined>();
  const [error, setError] = useState(false);
  const [samples, setSamples] = useState<ReadonlyMap<string, Observation>>(new Map());
  const [last, setLast] = useState('');
  const active = useRef<AbortController | undefined>(undefined);
  const stop = (): void => {
    if (!active.current) return;
    active.current.abort();
    active.current = undefined;
    setMode(undefined);
    setSamples(new Map());
    setLast('');
  };
  useEffect(() => {
    const token = getStoredToken();
    const changed = (): void => { if (getStoredToken() !== token) stop(); };
    const hide = (): void => { if (document.hidden) stop(); };
    const unsubscribe = subscribeStoredToken(stop);
    window.addEventListener('storage', changed);
    document.addEventListener('visibilitychange', hide);
    window.addEventListener('pagehide', stop);
    return () => {
      active.current?.abort();
      unsubscribe();
      window.removeEventListener('storage', changed);
      document.removeEventListener('visibilitychange', hide);
      window.removeEventListener('pagehide', stop);
    };
  }, []);
  const destination: Destination = kind === 'layout' ? { kind, id: layout.trim(), cell } : { kind, id: 'me1' };
  const valid = sources.length > 0 && sources.every(id => inputs.includes(id)) && /[a-z0-9]/iu.test(phrase)
    && /^[a-z0-9 ]+$/iu.test(phrase) && Number.isInteger(seconds) && seconds >= 3 && seconds <= 60
    && Number.isInteger(top) && Number.isInteger(height) && top >= 0 && height >= 1 && top + height <= 100
    && (kind !== 'layout' || (layout.trim() !== '' && Number.isInteger(cell) && cell >= 1));
  const start = (live: boolean): void => {
    if (!valid || active.current) return;
    if (live && !window.confirm(t`Arm automatic routing to ${kind} ${destination.id}? This can change live output. Only use trusted inputs.`)) return;
    const controller = new AbortController();
    active.current = controller;
    setError(false);
    setMode(live ? 'armed' : 'observe');
    void watch({ sources, phrase, seconds, top, height, destination, live }, controller.signal, sample => {
      if (controller.signal.aborted) return;
      setSamples(previous => new Map(previous).set(sample.source, sample));
      if (sample.state === 'qualified' || sample.state === 'submitted') setLast(sample.source);
    }).catch(() => {
      if (active.current === controller) { stop(); setError(true); }
    });
  };
  const status = {
    unavailable: t`Waiting for a fresh frame`, absent: t`No match`, matching: t`Match`,
    qualified: t`Would route`, submitted: t`Request submitted`, slow: t`Samples too slow. Watch fewer inputs.`,
  };
  return <>
    <p className="my-3 text-sm text-muted-foreground"><Trans>Watch up to four trusted inputs for English text. This starts idle sources. Keep this panel and tab visible. Closing or hiding it disarms the rule. Stop cannot undo a request already sent.</Trans></p>
    <fieldset disabled={mode !== undefined} className="space-y-4 disabled:opacity-70">
      <legend className="text-sm font-medium"><Trans>Watch inputs</Trans></legend>
      <div className="flex max-h-32 flex-wrap gap-3 overflow-auto">
        {inputs.length === 0 && <Trans>No preview inputs available.</Trans>}
        {inputs.map(id => <label key={id} className="flex items-center gap-2 text-sm"><input type="checkbox" checked={sources.includes(id)} disabled={sources.length >= 4 && !sources.includes(id)} onChange={e => { setSources(e.target.checked ? [...sources, id] : sources.filter(item => item !== id)); }} />{id}</label>)}
      </div>
      <div className="grid gap-3 text-sm sm:grid-cols-2 lg:grid-cols-4">
        <label htmlFor="vision-phrase"><Trans>Phrase (letters and digits)</Trans><Input id="vision-phrase" value={phrase} maxLength={80} onChange={e => { setPhrase(e.target.value); }} /></label>
        <label htmlFor="vision-seconds"><Trans>Hold (3–60 seconds)</Trans><Input id="vision-seconds" type="number" min={3} max={60} value={seconds} onChange={e => { setSeconds(e.target.valueAsNumber); }} /></label>
        <label htmlFor="vision-top"><Trans>Scan from top (%)</Trans><Input id="vision-top" type="number" min={0} max={99} value={top} onChange={e => { setTop(e.target.valueAsNumber); }} /></label>
        <label htmlFor="vision-height"><Trans>Band height (%)</Trans><Input id="vision-height" type="number" min={1} max={100 - top} value={height} onChange={e => { setHeight(e.target.valueAsNumber); }} /></label>
        <label><Trans>Destination</Trans><select className="block h-9 w-full rounded-md border bg-background px-2" value={kind} onChange={e => { const value = e.target.value; if (value === 'preview' || value === 'program' || value === 'layout') setKind(value); }}>
          <option value="layout"><Trans>Layout · insert and shift</Trans></option>
          <option value="preview"><Trans>M/E 1 · Preview</Trans></option>
          <option value="program"><Trans>M/E 1 · Program (live)</Trans></option>
        </select></label>
        {kind === 'layout' && <><label htmlFor="vision-layout"><Trans>Layout ID</Trans><Input id="vision-layout" value={layout} onChange={e => { setLayout(e.target.value); }} /></label>
          <label htmlFor="vision-cell"><Trans>Cell (starts at 1)</Trans><Input id="vision-cell" type="number" min={1} value={cell} onChange={e => { setCell(e.target.valueAsNumber); }} /></label></>}
      </div>
    </fieldset>
    <p className="my-3 text-sm">{kind === 'layout' ? <Trans>Updates the stored layout and all outputs that follow it. Later sources shift one cell. A new source displaces the last one. Check live destinations before arming.</Trans> : <Trans>The matching source must be available on a mixer input. A Program selection can go straight to air.</Trans>}</p>
    {mode === undefined ? <div className="flex gap-2">
      <Button disabled={!valid} onClick={() => { start(false); }}><Trans>Observe only</Trans></Button>
      <Button variant="destructive" disabled={!valid} onClick={() => { start(true); }}><Trans>Arm automatic routing</Trans></Button>
    </div> : <div className="space-y-2">
      <div className="flex items-center gap-3"><Button variant="destructive" onClick={stop}><Trans>Stop rule</Trans></Button>
        <strong>{mode === 'armed' ? <Trans>Armed</Trans> : <Trans>Observe only · no changes</Trans>}</strong>
        {samples.size === 0 && <Trans>Starting local OCR…</Trans>}</div>
      {Array.from(samples.values(), item => <div className="break-words text-sm" key={item.source}><b>{item.source}</b> · {status[item.state]} · {(item.elapsed / 1000).toFixed(1)} s · <bdi>{item.text}</bdi></div>)}
      {last && <p role="status">{mode === 'armed' ? <Trans>Last request: {last}. Check the destination for the result.</Trans> : <Trans>Last qualifying source: {last}. No change sent.</Trans>}</p>}
    </div>}
    {error && <p role="alert"><Trans>Rule stopped. Check OCR availability, permissions, input and destination. Verify the route before restarting.</Trans></p>}
  </>;
}
