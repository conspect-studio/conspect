// Per-display settings: volume, save as a device, and the technical details
// (address, output, receiver report) that the list keeps out of sight.
import { useState } from 'react';
import type { JSX } from 'react';
import { Trans, useLingui } from '@lingui/react/macro';

import type { CastSession } from '../api/cast-sessions';
import { useSaveCastSession, useSetCastVolume } from '../api/cast-sessionsQueries';
import { Button } from '../components/ui/button';
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from '../components/ui/dialog';
import { Input } from '../components/ui/input';
import { Label } from '../components/ui/label';
import { toast } from '../components/ui/use-toast';
import { sessionDetailLines, sessionName } from './castDisplays';

export function DisplaySettingsDialog({ session, onClose }: { readonly session: CastSession | null; readonly onClose: () => void }): JSX.Element {
  return (
    <Dialog open={session !== null} onOpenChange={(open): void => { if (!open) onClose(); }}>
      <DialogContent className="max-h-[90dvh] w-[calc(100%-2rem)] overflow-y-auto rounded-xl [overflow-wrap:anywhere]">{session !== null ? <Body key={session.id} session={session} onClose={onClose} /> : null}</DialogContent>
    </Dialog>
  );
}

function Body({ session, onClose }: { readonly session: CastSession; readonly onClose: () => void }): JSX.Element {
  const { t } = useLingui();
  const volume = useSetCastVolume();
  const save = useSaveCastSession();
  const [level, setLevel] = useState('50');
  const [deviceId, setDeviceId] = useState('');
  const [displayName, setDisplayName] = useState(session.name ?? '');
  const name = sessionName(session);
  const details = sessionDetailLines(session);

  const applyVolume = (): void => {
    const value = Number.parseInt(level, 10);
    if (!Number.isFinite(value) || value < 0 || value > 100) {
      toast({ title: t`Volume must be between 0 and 100`, variant: 'destructive' });
      return;
    }
    volume.mutate({ id: session.id, request: { level_percent: value } }, {
      onSuccess: (): void => { toast({ title: t`Volume change sent` }); },
      onError: (error): void => { toast({ title: t`Could not set the volume`, description: error.message, variant: 'destructive' }); },
    });
  };
  const saveDevice = (): void => {
    const id = deviceId.trim();
    if (id === '') {
      toast({ title: t`A device id is required`, variant: 'destructive' });
      return;
    }
    const label = displayName.trim();
    save.mutate({ id: session.id, request: { device_id: id, ...(label !== '' ? { display_name: label } : {}) } }, {
      onSuccess: (): void => { toast({ title: t`Saved as device` }); onClose(); },
      onError: (error): void => { toast({ title: t`Could not save as a device`, description: error.message, variant: 'destructive' }); },
    });
  };

  return (
    <>
      <DialogHeader>
        <DialogTitle><span lang="" dir="auto">{name}</span></DialogTitle>
        <DialogDescription><Trans>Cast settings</Trans></DialogDescription>
      </DialogHeader>
      {session.retry != null && <p className="text-sm text-muted-foreground"><Trans>Volume is available when playback resumes.</Trans></p>}
      {session.retry == null && session.player_state !== 'preempted' && session.ended !== true && <div className="grid gap-2">
        <Label htmlFor="cast-volume"><Trans>Volume</Trans> <output className="tabular-nums text-muted-foreground">{level}%</output></Label>
        <div className="flex items-center gap-3">
          <input
            id="cast-volume"
            type="range"
            min={0}
            max={100}
            className="min-h-11 flex-1 accent-primary"
            value={level}
            onChange={(e): void => { setLevel(e.target.value); }}
          />
          <Button variant="outline" className="min-h-11" disabled={volume.isPending} onClick={applyVolume}><Trans>Set volume</Trans></Button>
        </div>
      </div>}
      {session.stream_id == null && session.maintain !== true && <details className="rounded-md border p-3">
        <summary className="min-h-6 cursor-pointer text-sm font-medium"><Trans>Keep this display</Trans></summary>
        <div className="mt-3 grid gap-3">
          <p className="text-sm text-muted-foreground"><Trans>Save this display as a permanent device.</Trans></p>
          <div className="grid gap-1.5">
            <Label htmlFor="cast-save-id"><Trans>Device id</Trans></Label>
            <Input id="cast-save-id" value={deviceId} placeholder={t`e.g. cast-lobby`} onChange={(e): void => { setDeviceId(e.target.value); }} />
          </div>
          <div className="grid gap-1.5">
            <Label htmlFor="cast-save-name"><Trans>Display name (optional)</Trans></Label>
            <Input id="cast-save-name" value={displayName} onChange={(e): void => { setDisplayName(e.target.value); }} />
          </div>
          <Button variant="outline" className="min-h-11 w-fit" disabled={save.isPending} onClick={saveDevice}><Trans>Save as device</Trans></Button>
        </div>
      </details>}
      <details className="rounded-md border p-3" open={session.retry !== null && session.retry !== undefined ? true : undefined}>
        <summary className="min-h-6 cursor-pointer text-sm font-medium"><Trans>Details</Trans></summary>
        <dl className="mt-3 grid grid-cols-[auto_minmax(0,1fr)] [overflow-wrap:anywhere] gap-x-4 gap-y-1 text-sm">
          <dt className="text-muted-foreground"><Trans>Address</Trans></dt><dd><code lang="" dir="auto">{session.address}</code></dd>
          <dt className="text-muted-foreground"><Trans>Output</Trans></dt><dd><code>{session.output}</code></dd>
          <dt className="text-muted-foreground"><Trans>Engine state</Trans></dt><dd>{session.state}</dd>
          {details.length > 0 ? (<><dt className="text-muted-foreground"><Trans>Receiver</Trans></dt><dd lang="" dir="auto">{details.join(' · ')}</dd></>) : null}
          {session.retry !== null && session.retry !== undefined ? (
            <><dt className="text-muted-foreground"><Trans>Reconnect</Trans></dt><dd>{session.retry.reason} · <Trans>attempt {session.retry.attempt}, every {session.retry.delay_seconds}s</Trans></dd></>
          ) : null}
          <dt className="text-muted-foreground"><Trans>Session</Trans></dt><dd><code>{session.id}</code></dd>
        </dl>
      </details>
    </>
  );
}
