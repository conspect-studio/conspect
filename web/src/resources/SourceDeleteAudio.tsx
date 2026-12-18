import { useState } from 'react';
import type { JSX } from 'react';
import { Trans } from '@lingui/react/macro';
import { Button } from '../components/ui/button';
import { useAudioRouting, useSaveAudioRouting } from './audioRouting';

interface Props {
  readonly id: string;
  readonly sources: readonly { id: string; name: string }[];
  readonly actions: (blocked: boolean, saving: boolean) => JSX.Element;
}

/** Audio input IDs must be unique. Change only the input, never the output slot. */
export function SourceDeleteAudio({ id, sources, actions }: Props): JSX.Element {
  const audio = useAudioRouting();
  const save = useSaveAudioRouting();
  const [choice, setChoice] = useState<{ id: string; etag: string }>();
  const document = audio.data?.state.routing;
  const etag = audio.data?.etag;
  const route = document?.routes.find((item) => item.input_id === id);
  const available = sources.filter((source) => !document?.routes.some((item) => item.input_id === source.id));
  const selected = choice && choice.etag === etag && available.some((item) => item.id === choice.id) ? choice.id : '';
  const unavailable = !audio.isSuccess || audio.fetchStatus !== 'idle';
  const reassign = (): void => {
    if (!document || !route || !etag || !selected || unavailable || save.isPending) return;
    const routes = document.routes.map((item) => item === route ? { ...item, input_id: selected } : item);
    setChoice(undefined);
    save.mutate({ document: { ...document, routes }, etag });
  };
  return (
    <>
      <code dir="auto" className="break-all">{id}</code>
      {audio.isError ? (
        <p role="alert"><Trans>Cannot verify audio routing.</Trans>{' '}
          <Button variant="outline" onClick={() => { void audio.refetch(); }}><Trans>Retry</Trans></Button>
        </p>
      ) : !audio.data ? <p role="status"><Trans>Checking audio routing…</Trans></p> : route && (
        <div className="grid gap-3 text-sm">
          <p><Trans>This source feeds audio. Reassign its input before deletion. The track and output slots stay in place.</Trans></p>
          {route.target_track && <p><Trans>Track: <strong>{route.target_track}</strong></Trans></p>}
          {route.include_in_program_bus && <p><Trans>This also changes Program audio.</Trans></p>}
          {available.length > 0 && etag ? (
            <>
              <label className="grid gap-1">
                <Trans>Replacement audio source</Trans>
                <select className="w-full min-w-0 rounded border bg-background p-2" value={selected}
                  disabled={save.isPending || unavailable}
                  onChange={(event) => { setChoice({ id: event.target.value, etag }); }}>
                  <option value=""><Trans>Choose a source</Trans></option>
                  {available.map((item) => <option key={item.id} value={item.id}>{item.name} ({item.id})</option>)}
                </select>
              </label>
              <p><Trans>Reassignment saves immediately. It stays in effect if you cancel or if another dependency, such as a layout, blocks deletion.</Trans></p>
              <Button disabled={!selected || unavailable || save.isPending} onClick={reassign}><Trans>Reassign audio</Trans></Button>
            </>
          ) : <a className="underline" href="/audio"><Trans>Review routes in Audio</Trans></a>}
        </div>
      )}
      {save.isError && <p role="alert"><Trans>Could not confirm reassignment. Check the current route. Reopen this dialog before deletion.</Trans> {save.error.message}</p>}
      {save.isSuccess && <p role="status">
        {save.data.apply === 'live' ? <Trans>Audio reassigned live.</Trans>
          : save.data.apply === 'partial' ? <Trans>Audio saved but not fully live. Reconfigure the output to apply discrete tracks.</Trans>
          : save.data.apply === 'restart' ? <Trans>Audio saved. A restart is required.</Trans>
          : <Trans>Audio saved. Live status is unknown.</Trans>}
      </p>}
      {actions(unavailable || route !== undefined || save.isPending || save.isError, save.isPending)}
    </>
  );
}
