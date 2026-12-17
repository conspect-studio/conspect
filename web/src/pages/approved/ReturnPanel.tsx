import { useId, useState, type JSX } from 'react';
import { Trans } from '@lingui/react/macro';
import { useMutation } from '@tanstack/react-query';
import { planReturn, type BusEntry, type ReturnPatch } from '../../api/buses';
import type { MultiviewApiClient } from '../../api/client';
import type { Layout } from '../../api/layouts';
import type { OutputPatchView } from '../../api/patch';
import { Input } from '../../components/ui/input';
import { Button } from '../../components/ui/button';

interface Props {
  client: MultiviewApiClient;
  entries: readonly BusEntry[];
  outputs: readonly OutputPatchView[];
  layouts: readonly Layout[];
  enabled: boolean;
  locked: boolean;
}

function emptyCells(body: unknown): string[] {
  if (!body || typeof body !== 'object' || !('cells' in body) || !Array.isArray(body.cells)) return [];
  if ('routed_feedback' in body && (!Array.isArray(body.routed_feedback) || body.routed_feedback.length)) return [];
  return (body.cells as unknown[]).flatMap((cell) => {
    if (!cell || typeof cell !== 'object' || !('id' in cell) || typeof cell.id !== 'string' || !cell.id
      || !('source' in cell) || !cell.source || typeof cell.source !== 'object' || Array.isArray(cell.source)) return [];
    return 'input_id' in cell.source && cell.source.input_id != null ? [] : [cell.id];
  });
}

function choices({ entries, outputs, layouts }: Props) {
  const sources = new Map<string, { source: string; width: number; height: number }>();
  const cells = new Map<string, { destination: string; layout: string; cell: string }>();
  const sizes = new Map(entries.flatMap(({ address: a, formatted }) =>
    a.node === 'local' && a.plane === 'video' && a.tap?.stage === 'formatted' && a.track == null && a.producer.kind === 'output' && formatted
      ? [[a.producer.id, formatted] as const] : []));
  for (const { output, video } of outputs) {
    const slot = video.find(v => v.slot === 0);
    if (!slot?.live || slot.degraded || slot.pending || !slot.source || typeof slot.source !== 'object') continue;
    const feed = slot.source;
    const size = sizes.get(output);
    if ('source' in feed && typeof feed.source === 'string' && size) {
      sources.set(output, { source: feed.source, width: size.width, height: size.height });
    }
    if ('layout' in feed && typeof feed.layout === 'string') {
      const layout = feed.layout;
      for (const cell of emptyCells(layouts.find(l => l.id === layout)?.body)) {
        cells.set(JSON.stringify([output, layout, cell]), { destination: output, layout, cell });
      }
    }
  }
  return { sources, cells };
}

function Review({ client, body }: { client: MultiviewApiClient; body: ReturnPatch }): JSX.Element {
  const review = useMutation({ mutationFn: () => planReturn(client, body), retry: false });
  const plan = review.data;
  return <div className="space-y-3">
    <Button type="button" variant="outline" disabled={review.isPending} onClick={() => { review.mutate(); }}><Trans>Review return</Trans></Button>
    {review.isError && <p role="alert"><Trans>Return unavailable. Check that the wall is exclusive, the cell is empty and both outputs are settled.</Trans></p>}
    {plan && <div className="space-y-2 rounded border p-3" role="status">
      <strong><Trans>Class 1 · Temporary video only</Trans></strong>
      <p className="break-all font-mono">{body.source} → {body.upstream} → {body.layout} / {body.cell} → {body.destination}</p>
      <dl className="grid grid-cols-2 gap-2 tabular-nums md:grid-cols-4">
        <div><dt><Trans>Submitted size</Trans></dt><dd>{plan.sample.width} × {plan.sample.height}</dd></div>
        <div><dt><Trans>History bytes before sharing</Trans></dt><dd>{plan.history_bytes}</dd></div>
        <div><dt><Trans>Sample tick</Trans></dt><dd>{plan.sample.tick}</dd></div>
        <div><dt><Trans>Estimated end tick</Trans></dt><dd>{plan.end_tick}</dd></div>
      </dl>
      <p><Trans>Review reserves no capacity. Audio and tally do not change. Missing frames show the cell slate.</Trans></p>
      {!plan.submission_enabled && <p><Trans>Planning only. Submission requires an unrestricted operator and an enabled engine.</Trans></p>}
    </div>}
  </div>;
}

export function ReturnPanel(props: Props): JSX.Element {
  const id = useId();
  const [upstream, setUpstream] = useState('');
  const [target, setTarget] = useState('');
  const [delay, setDelay] = useState('2');
  const [duration, setDuration] = useState('300');
  const { sources, cells } = choices(props);
  const input = sources.get(upstream);
  const dest = cells.get(target);
  const valid = Number.isInteger(+delay) && +delay > 0 && Number.isInteger(+duration) && +duration > +delay + 1 && +duration <= 9000;
  const body = input && dest && valid ? { upstream, source: input.source, ...dest, delay: +delay, duration: +duration } : undefined;
  return <details className="rounded border p-3 text-sm">
    <summary className="cursor-pointer font-semibold"><Trans>Temporary video return</Trans></summary>
    {!props.enabled ? <p role="status"><Trans>Waiting for write access and current routing readback.</Trans></p>
      : !sources.size || !cells.size ? <p><Trans>Route a direct source to an encoder and a layout with an empty named cell to another output.</Trans></p>
        : <div className="mt-3 space-y-3">
          <p><Trans>Send a delayed copy of the formatted picture before encoding. This changes a live output, not the saved layout.</Trans></p>
          <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-[2fr_2fr_1fr_1fr]">
            <label className="grid gap-1"><Trans>Encoder input</Trans>
              <select className="h-9 rounded border bg-background" value={input ? upstream : ''} onChange={e => { setUpstream(e.target.value); }}>
                <option value="">—</option>
                {[...sources].map(([id, s]) => <option key={id} value={id}>{id} · {s.source} · {s.width} × {s.height}</option>)}
              </select>
            </label>
            <label className="grid gap-1"><Trans>Destination cell</Trans>
              <select className="h-9 rounded border bg-background" value={dest ? target : ''} onChange={e => { setTarget(e.target.value); }}>
                <option value="">—</option>
                {[...cells].map(([id, c]) => <option key={id} value={id}>{c.destination} · {c.layout} / {c.cell}</option>)}
              </select>
            </label>
            <label htmlFor={`${id}-delay`}><Trans>Delay (ticks)</Trans><Input id={`${id}-delay`} type="number" min={1} value={delay} onChange={e => { setDelay(e.target.value); }} /></label>
            <label htmlFor={`${id}-duration`}><Trans>Duration (ticks)</Trans><Input id={`${id}-duration`} type="number" min={3} max={9000} value={duration} onChange={e => { setDuration(e.target.value); }} /></label>
          </div>
          {!valid && <p role="alert"><Trans>Use a positive whole delay and allow at least two more ticks for duration, up to 9000.</Trans></p>}
          {body && <Review key={JSON.stringify([body, input, props.locked])} client={props.client} body={body} />}
        </div>}
  </details>;
}
