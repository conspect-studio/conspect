import { useId, useMemo, useState, type JSX } from 'react';
import { Trans } from '@lingui/react/macro';
import { busAddressKey, type BusAddress, type BusEntry } from '../../api/buses';
import { Input } from '../../components/ui/input';
import { Button } from '../../components/ui/button';

/** Stable route fields, not display labels, disambiguate identical names. */
function path({ node, producer, plane, track, tap }: BusAddress): string {
  const owner = producer.kind === 'cell' ? `${producer.layout}/${producer.cell}`
    : producer.kind === 'delay' ? `${producer.id}+${String(producer.ticks)}` : producer.id;
  const stage = tap?.stage === 'derived' ? `derived:${tap.key}` : tap?.stage ?? 'auto';
  return [node, producer.kind, owner, plane, track, stage].filter(Boolean).join(' / ');
}

/** Follow only visible edges. A diamond or delayed feedback must not duplicate
 * a bus, report the starting point as impacted, or recurse indefinitely. */
function traceBuses(entries: readonly BusEntry[], selected: string) {
  const index = new Map(entries.map((row) => [busAddressKey(row.address), row]));
  const current = index.get(selected);
  const inputs = entries.filter((row) => row.consumers.some((addr) => busAddressKey(addr) === selected));
  const downstream: BusEntry[] = [];
  const seen = new Set([selected]);
  const queue = [...(current?.consumers ?? [])];
  for (const address of queue) {
    const key = busAddressKey(address);
    if (seen.has(key)) continue;
    seen.add(key);
    const next = index.get(key);
    if (next === undefined) continue;
    downstream.push(next);
    for (const consumer of next.consumers) queue.push(consumer);
  }
  return { current, inputs, downstream };
}

function FeedWork({ work }: { work: NonNullable<BusEntry['work']> }): JSX.Element {
  return <div className="space-y-2 border-t pt-3">
    <h4 className="font-semibold"><Trans>Shared feed work</Trans></h4>
    <p className="text-xs text-muted-foreground"><Trans>Approximate totals since this feed opened, before encoder conversion. Outputs can share a feed. Do not add their counts.</Trans></p>
    <dl className="grid grid-cols-2 gap-2 text-xs tabular-nums sm:grid-cols-3 lg:grid-cols-5">
      <div><dt><Trans>Feed size</Trans></dt><dd>{work.width} × {work.height}</dd></div>
      <div><dt><Trans>Last published tick</Trans></dt><dd>{work.tick}</dd></div>
      <div><dt><Trans>Frames published</Trans></dt><dd>{work.published}</dd></div>
      <div><dt><Trans>Source or preview fits</Trans></dt><dd>{work.fitted}</dd></div>
      <div><dt><Trans>Whole pictures reused</Trans></dt><dd>{work.reused}</dd></div>
      <div><dt><Trans>Shared cells</Trans></dt><dd>{work.shared_cells}</dd></div>
      <div><dt><Trans>Box blits</Trans></dt><dd>{work.box_blits}</dd></div>
      <div><dt><Trans>Layouts forwarded</Trans></dt><dd>{work.forwarded}</dd></div>
      <div><dt><Trans>Overlay bakes</Trans></dt><dd>{work.baked}</dd></div>
    </dl>
    {work.history ? <>
      <h4 className="font-semibold"><Trans>Clean frame store</Trans></h4>
      <p className="text-xs text-muted-foreground"><Trans>One writer for all delayed cells. Counts restart when the writer changes. Missing reads include startup and skipped ticks.</Trans></p>
      <dl className="grid grid-cols-2 gap-2 text-xs tabular-nums sm:grid-cols-3">
        <div><dt><Trans>Reserved bytes</Trans></dt><dd>{work.history.reserved_bytes}</dd></div>
        <div><dt><Trans>Bytes copied</Trans></dt><dd>{work.history.copied_bytes}</dd></div>
        <div><dt><Trans>Copies avoided</Trans></dt><dd>{work.history.reused}</dd></div>
        <div><dt><Trans>Missing cell reads</Trans></dt><dd>{work.history.missing_reads}</dd></div>
        <div><dt><Trans>No spare buffer</Trans></dt><dd>{work.history.exhausted}</dd></div>
        <div><dt><Trans>Incompatible frames</Trans></dt><dd>{work.history.incompatible}</dd></div>
      </dl>
    </> : null}
  </div>;
}

function FormattedVideo({ sample }: { sample: NonNullable<BusEntry['formatted']> }): JSX.Element {
  return <div className="space-y-2 border-t pt-3">
    <h4 className="font-semibold"><Trans>Encoder input</Trans></h4>
    <p className="text-xs text-muted-foreground"><Trans>Actual frames submitted after sizing, including repeated frames. Outputs sharing this encoder share its count.</Trans></p>
    <dl className="grid grid-cols-2 gap-2 text-xs tabular-nums sm:grid-cols-3">
      <div><dt><Trans>Submitted size</Trans></dt><dd>{sample.width} × {sample.height}</dd></div>
      <div><dt><Trans>Last submitted tick</Trans></dt><dd>{sample.tick}</dd></div>
      <div><dt><Trans>Frames submitted</Trans></dt><dd>{sample.submitted}</dd></div>
    </dl>
  </div>;
}

function EncodedVideo({ sample }: { sample: NonNullable<BusEntry['encoded']> }): JSX.Element {
  return <div className="space-y-2 border-t pt-3">
    <h4 className="font-semibold"><Trans>Encoded video offered to this output</Trans></h4>
    <p className="text-xs text-muted-foreground"><Trans>Totals since the output started, including earlier routes. These count packets offered to the transport, not confirmed delivery or separate encoder work.</Trans></p>
    <dl className="grid grid-cols-2 gap-2 text-xs tabular-nums lg:grid-cols-4">
      <div><dt><Trans>Video windows</Trans></dt><dd>{sample.windows}</dd></div>
      <div><dt><Trans>Video packets</Trans></dt><dd>{sample.packets}</dd></div>
      <div><dt><Trans>Payload bytes</Trans></dt><dd>{sample.bytes}</dd></div>
      <div><dt><Trans>Keyframes</Trans></dt><dd>{sample.keyframes}</dd></div>
    </dl>
  </div>;
}

const PAGE = 30;
function BusList({ rows, select }: { rows: readonly BusEntry[]; select: (key: string) => void }): JSX.Element {
  const [limit, setLimit] = useState(PAGE);
  return <div className="max-h-64 overflow-auto">
    {rows.slice(0, limit).map(({ address, label }) => {
      const key = busAddressKey(address);
      return <button type="button" key={key} className="block w-full rounded px-2 py-2 text-left break-all hover:bg-muted focus-visible:outline-offset-[-2px]" onClick={() => { select(key); }}>
        <span className="font-medium">{label}</span>
        <code className="block text-xs text-muted-foreground">{path(address)}</code>
      </button>;
    })}
    {rows.length > limit && <Button type="button" variant="outline" onClick={() => { setLimit(limit + PAGE); }}><Trans>Show more buses</Trans></Button>}
  </div>;
}

function Browser({ entries, confirmed }: { entries: readonly BusEntry[]; confirmed: boolean }): JSX.Element {
  const [query, setQuery] = useState('');
  const searchId = useId();
  const [selected, select] = useState('');
  const { current, inputs, downstream } = useMemo(() => traceBuses(entries, selected), [entries, selected]);
  if (!confirmed) return <p role="status"><Trans>Waiting for current routing readback. Connections and counters are hidden.</Trans></p>;
  if (!current) {
    const words = query.trim().toLowerCase().split(/\s+/);
    const matches = entries.filter((row) => {
      const text = `${row.label} ${path(row.address)}`.toLowerCase();
      return words.every((word) => text.includes(word));
    });
    return <div className="space-y-2 pt-2">
      {selected !== '' && <p role="status"><Trans>The selected bus is no longer visible.</Trans></p>}
      <label className="block" htmlFor={searchId}><Trans>Find a bus or track</Trans></label>
      <Input id={searchId} type="search" value={query} onChange={(event) => { setQuery(event.target.value); select(''); }} />
      {matches.length === 0 && <p role="status"><Trans>No matching buses.</Trans></p>}
      <BusList key={query} rows={matches} select={select} />
    </div>;
  }
  const count = downstream.length;
  return <div className="space-y-3 pt-2" key={selected}>
    <Button type="button" variant="outline" onClick={() => { select(''); }}><Trans>Back to bus search</Trans></Button>
    <h3 className="font-semibold break-all">{current.label}<code className="block text-xs">{path(current.address)}</code></h3>
    <p className="text-xs text-muted-foreground"><Trans>Only visible connections are listed. Saved layout bindings are included even when the layout is off air. Selecting a bus here does not change routing.</Trans></p>
    <div className="grid gap-2 md:grid-cols-2">
      <div><h4><Trans>Direct inputs</Trans></h4>{inputs.length === 0 ? <Trans>None visible</Trans> : <BusList rows={inputs} select={select} />}</div>
      <div><h4><Trans>Downstream buses ({count})</Trans></h4><BusList rows={downstream} select={select} /></div>
    </div>
    {current.work && <FeedWork work={current.work} />}
    {current.formatted && <FormattedVideo sample={current.formatted} />}
    {current.encoded && <EncodedVideo sample={current.encoded} />}
  </div>;
}

export function BusInspector({ entries, confirmed }: { entries: readonly BusEntry[]; confirmed: boolean }): JSX.Element {
  const [open, setOpen] = useState(false);
  return <details className="rounded border p-3 text-sm" onToggle={(event) => { setOpen(event.currentTarget.open); }}>
    <summary className="cursor-pointer font-medium"><Trans>Inspect bus connections</Trans></summary>
    {open && <Browser entries={entries} confirmed={confirmed} />}
  </details>;
}
