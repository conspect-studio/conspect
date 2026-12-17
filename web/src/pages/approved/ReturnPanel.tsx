import { useEffect, useId, useRef, useState, type JSX } from 'react';
import { Trans } from '@lingui/react/macro';
import { createPortal } from 'react-dom';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { applyReturn, cancelReturn, getReturn, planReturn, type BusEntry, type ReturnPatch, type ReturnPlan, type ReturnStatus } from '../../api/buses';
import { newIdempotencyKey, OperationApiError } from '../../api/operations';
import type { MultiviewApiClient } from '../../api/client';
import type { Layout } from '../../api/layouts';
import type { OutputPatchView } from '../../api/patch';
import { Input } from '../../components/ui/input';
import { Button } from '../../components/ui/button';

interface Props {
  banner?: HTMLElement | null;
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
    return Object.entries(cell.source).every(([key, value]) => key === 'input_id' && value == null) ? [cell.id] : [];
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

interface Submission {
  body: ReturnPatch;
  plan: ReturnPlan;
  key: string;
  started: number;
  monotonic: number;
}

// Keep a minute of margin below the shortest possible server replay lifetime.
function remaining(attempt: Submission): number {
  const elapsed = Date.now() - attempt.started;
  return elapsed < 0 ? 0 : Math.max(0, 240000 - Math.max(elapsed, performance.now() - attempt.monotonic));
}

function Retry({ attempt, disabled, retry }: { attempt: Submission; disabled: boolean; retry: () => void }): JSX.Element {
  const [expired, setExpired] = useState(() => remaining(attempt) === 0);
  useEffect(() => {
    const timer = window.setTimeout(() => { setExpired(true); }, remaining(attempt));
    return () => { window.clearTimeout(timer); };
  }, [attempt]);
  if (expired) return <p role="alert"><Trans>Retry window expired. Verify the output before planning another return.</Trans></p>;
  return <Button type="button" disabled={disabled} onClick={() => {
    if (remaining(attempt) === 0) setExpired(true);
    else retry();
  }}><Trans>Retry same return</Trans></Button>;
}

function Monitor({ client, accepted, close }: { client: MultiviewApiClient; accepted: ReturnStatus; close: () => void }): JSX.Element {
  const id = accepted.operation_id;
  const queryClient = useQueryClient();
  const refresh = () => { void queryClient.invalidateQueries({ queryKey: ['buses'] }); };
  const release = useMutation({ mutationFn: () => cancelReturn(client, id), retry: false, networkMode: 'always', onSuccess: refresh });
  const read = useQuery({
    queryKey: ['formatted-return', id], queryFn: () => getReturn(client, id), initialData: accepted,
    enabled: !accepted.finished && !release.isSuccess, retry: false, gcTime: 0,
    refetchInterval: q => q.state.data?.finished || (q.state.error instanceof OperationApiError && q.state.error.status === 404) ? false : 1000,
  });
  // Never let an earlier GET undo a successful release.
  const status = release.data ?? read.data;
  const tick = status.applied_tick;
  const missing = read.error instanceof OperationApiError && read.error.status === 404;
  return <div className="space-y-2">
    <code className="break-all text-xs">{id}</code>
    <div role="status">
      {status.finished ? tick == null
        ? <p><Trans>Return not applied. The router rejected it or the lease ended before acceptance.</Trans></p>
        : <p><Trans>Lease released. Applied at tick {tick}. Previously encoded pictures may still be in flight.</Trans></p>
        : read.isError ? <p><Trans>Operation status unavailable. Do not assume the return has stopped.</Trans></p>
          : tick == null ? <p><Trans>Queued. Waiting for the routing boundary.</Trans></p>
            : <p><Trans>Applied at tick {tick}. Downstream delivery is not confirmed.</Trans></p>}
    </div>
    {release.isError && !status.finished && <p role="alert"><Trans>Release not confirmed. Retry release or check the output.</Trans></p>}
    {!status.finished && <Button type="button" variant="outline" disabled={release.isPending} onClick={() => { release.mutate(); }}><Trans>Release return</Trans></Button>}
    {(status.finished || missing) && <Button type="button" variant="outline" onClick={close}><Trans>Dismiss operation</Trans></Button>}
  </div>;
}

function Review({ client, body, locked, submit }: { client: MultiviewApiClient; body: ReturnPatch; locked: boolean; submit: (submission: Submission) => void }): JSX.Element {
  const review = useMutation({ mutationFn: () => planReturn(client, body), retry: false, networkMode: 'always' });
  const plan = review.data;
  return <div className="space-y-3">
    <Button type="button" variant="outline" disabled={review.isPending} onClick={() => { review.mutate(); }}><Trans>Review return</Trans></Button>
    {review.isError && <p role="alert">{review.error instanceof OperationApiError && review.error.detail ? review.error.detail : <Trans>Return unavailable. Check that the wall is exclusive, the cell is empty and both outputs are settled.</Trans>}</p>}
    {plan && <div className="space-y-2 rounded border p-3" role="status">
      <strong><Trans>Class 1 · Temporary video only</Trans></strong>
      <p className="break-all font-mono">{body.source} → {body.upstream} → {body.layout} / {body.cell} → {body.destination}</p>
      <dl className="grid grid-cols-2 gap-2 tabular-nums md:grid-cols-4">
        <div><dt><Trans>Submitted size</Trans></dt><dd>{plan.sample.width} × {plan.sample.height}</dd></div>
        <div><dt><Trans>Buffer size (bytes, unshared)</Trans></dt><dd>{plan.history_bytes}</dd></div>
        <div><dt><Trans>Sample tick</Trans></dt><dd>{plan.sample.tick}</dd></div>
        <div><dt><Trans>Estimated stop tick</Trans></dt><dd>{plan.end_tick}</dd></div>
      </dl>
      <p><Trans>The end tick is recalculated at submission. Review reserves no capacity. Audio and tally do not change. Missing frames show the cell slate.</Trans></p>
      {!plan.submission_enabled && <p><Trans>Planning only. Submission requires an unrestricted operator and an enabled engine.</Trans></p>}
      {plan.submission_enabled && (locked ? <p><Trans>Takes are locked. Unlock and review again to change the live wall.</Trans></p>
        : <Button type="button" onClick={() => { submit({ body, plan, key: newIdempotencyKey(), started: Date.now(), monotonic: performance.now() }); }}><Trans>Apply return</Trans></Button>)}
    </div>}
  </div>;
}

export function ReturnPanel(props: Props): JSX.Element {
  const id = useId();
  const [upstream, setUpstream] = useState('');
  const [target, setTarget] = useState('');
  const [delay, setDelay] = useState('2');
  const [duration, setDuration] = useState('300');
  // Keep the operation outside keyed review state: the destination can lose
  // its ordinary layout proof precisely because this return was applied.
  const active = useRef(false);
  const apply = useMutation({
    mutationFn: ({ body, plan, key }: Submission) => applyReturn(props.client, body, plan, key),
    retry: false, networkMode: 'always',
  });
  const submit = (submission: Submission) => {
    if (active.current || !props.enabled || props.locked) return;
    active.current = true;
    apply.mutate(submission);
  };
  const summary = useRef<HTMLElement>(null);
  const close = () => { active.current = false; apply.reset(); summary.current?.focus(); };
  const attempt = apply.variables;
  const refused = apply.error instanceof OperationApiError && [403, 409, 412, 422, 428, 429].includes(apply.error.status ?? 0);
  const { sources, cells } = choices(props);
  const input = sources.get(upstream);
  const dest = cells.get(target);
  const valid = Number.isInteger(+delay) && +delay > 0 && Number.isInteger(+duration) && +duration > +delay + 1 && +duration <= 9000;
  const body = input && dest && valid ? { upstream, source: input.source, ...dest, delay: +delay, duration: +duration } : undefined;
  const notice = useRef<HTMLElement>(null);
  useEffect(() => { if (attempt) notice.current?.focus(); }, [attempt]);
  const operation = attempt && <section tabIndex={-1} ref={notice} className="scroll-mt-24 space-y-2 rounded border border-amber-400 bg-slate-950 p-4 text-sm text-white">
      <h3 className="font-bold text-amber-300"><Trans>Temporary video return · {attempt.body.destination}</Trans></h3>
      <p><Trans>The matrix shows the base route. Check the output for the actual picture.</Trans></p>
      <p className="break-all font-mono">{attempt.body.source} → {attempt.body.upstream} → {attempt.body.layout} / {attempt.body.cell} → {attempt.body.destination}</p>
      {apply.isPending && <p role="status"><Trans>Submitting reviewed return…</Trans></p>}
      {apply.data && <Monitor client={props.client} accepted={apply.data} close={close} />}
      {apply.isError && <div className="space-y-2">
        {refused && apply.error instanceof OperationApiError ? <p role="alert">
          {apply.error.status === 412 ? <Trans>Wall changed. Dismiss and review the current wall again.</Trans>
            : apply.error.status === 429 ? <Trans>Too many requests. Wait before a new review.</Trans>
              : apply.error.status === 403 ? <Trans>Permission denied. Check your access.</Trans>
                : <Trans>Return refused. Review the current wall again.</Trans>} {apply.error.detail}
        </p>
          : <p role="alert"><Trans>Submission unconfirmed. Check the output. Retry only with the same key within four minutes.</Trans></p>}
        {!refused && <Retry attempt={attempt} disabled={!props.enabled || props.locked} retry={() => { apply.mutate(attempt); }} />}
        <Button type="button" variant="outline" onClick={close}><Trans>Dismiss operation</Trans></Button>
      </div>}
    </section>;
  return <>
    {props.banner && operation ? createPortal(operation, props.banner) : operation}
    <details className="rounded border p-3 text-sm">
    <summary ref={summary} className="cursor-pointer font-semibold"><Trans>Temporary video return</Trans></summary>
    {attempt ? <Button type="button" variant="outline" onClick={() => { notice.current?.focus(); }}><Trans>View return status and controls</Trans></Button> : !props.enabled ? <p role="status"><Trans>Waiting for write access and current routing readback.</Trans></p>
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
          {body && <Review key={JSON.stringify([body, input, props.locked])} client={props.client} body={body} locked={props.locked} submit={submit} />}
        </div>}
  </details></>;
}
