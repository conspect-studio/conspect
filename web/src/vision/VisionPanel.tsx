import './vision.css';
import { lazy, Suspense, useEffect, useState } from 'react';
import type { JSX } from 'react';
import { Trans } from '@lingui/react/macro';
import { subscribeStoredToken } from '../api/token';
import { Button } from '../components/ui/button';

const Inspector = lazy(async () => ({ default: (await import('./Inspector')).Inspector }));
const Search = lazy(async () => ({ default: (await import('./SearchMetadata')).SearchMetadata }));
const FastMonitor = lazy(async () => ({ default: (await import('./FastMonitor')).FastMonitor }));

/** Unmount on close, navigation or credential changes. Never start a background watch. */
export function VisionPanel({ inputs }: { inputs: readonly string[] }): JSX.Element {
  const [open, setOpen] = useState(false);
  return (
    <details
      className="vision-workspace my-3 rounded-lg border p-4"
      onToggle={(event) => {
        setOpen(event.currentTarget.open);
      }}
    >
      <summary className="cursor-pointer font-semibold">
        <Trans>Vision · Inspect and search</Trans>
      </summary>
      {open && <Workspace inputs={inputs} />}
    </details>
  );
}

function Workspace({ inputs }: { inputs: readonly string[] }): JSX.Element {
  const [selected, setSelected] = useState(inputs[0] ?? '');
  if (!selected && inputs[0]) setSelected(inputs[0]);
  const [locked, setLocked] = useState(false);
  const [search, setSearch] = useState(false);
  const [expired, setExpired] = useState(false);
  useEffect(() => {
    const clear = (): void => {
      setExpired(true);
    };
    const unsubscribe = subscribeStoredToken(clear);
    const change = (event: StorageEvent): void => {
      if (!event.key || event.key === 'multiview.apiToken') clear();
    };
    window.addEventListener('storage', change);
    return () => {
      unsubscribe();
      window.removeEventListener('storage', change);
    };
  }, []);
  if (expired)
    return (
      <p role="alert">
        <Trans>Credentials changed. Reload Monitoring to inspect inputs.</Trans>
      </p>
    );
  const source = selected || inputs[0];
  return (
    <div className="mt-4 space-y-4">
      <p className="text-sm text-muted-foreground">
        <Trans>Local AI predictions · Metadata only. No recording or Program changes.</Trans>
      </p>
      <div className="flex flex-wrap items-end gap-3">
        <label className="min-w-0 text-sm">
          <Trans>Vision input</Trans>
          <select
            className="mt-1 block h-10 w-full max-w-80 rounded-md border bg-background px-3 disabled:opacity-60"
            value={source ?? ''}
            disabled={locked || !inputs.length}
            onChange={(e) => {
              setSelected(e.target.value);
            }}
          >
            {source && !inputs.includes(source) && <option disabled value={source}>{source}</option>}
            {inputs.map((id) => (
              <option key={id} value={id}>
                {id}
              </option>
            ))}
          </select>
        </label>
        <Button
          type="button"
          className="ms-auto"
          disabled={locked}
          variant="outline"
          onClick={() => { setSearch(!search); }}
        >
          {search ? <Trans>Back to inspector</Trans> : <Trans>Search saved metadata</Trans>}
          <span aria-hidden="true" className="rtl:rotate-180">{search ? '←' : '→'}</span>
        </Button>
      </div>
      {!source || !inputs.includes(source) ? (
        <p role="status">
          <Trans>Choose an available input.</Trans>
        </p>
      ) : (
        <Suspense
          fallback={
            <p role="status">
              <Trans>Loading vision tools…</Trans>
            </p>
          }
        >
          {search ? (
            <Search key={source} source={source} />
          ) : (
            <div className="space-y-4">
              <details className="rounded-lg border p-3">
                <summary className="cursor-pointer font-semibold"><Trans>Fast inspection and server monitor</Trans></summary>
                <div className="mt-3"><FastMonitor key={`fast-${source}`} source={source} /></div>
              </details>
              <Inspector key={source} source={source} onLock={setLocked} />
            </div>
          )}
        </Suspense>
      )}
    </div>
  );
}
