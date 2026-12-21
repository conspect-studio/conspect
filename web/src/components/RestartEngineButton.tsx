import { useEffect, useRef, useState } from 'react';
import type { JSX } from 'react';
import { Trans } from '@lingui/react/macro';

import { createApiClient } from '../api/client';
import { Button } from './ui/button';
import {
  Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle,
} from './ui/dialog';

type Phase = 'idle' | 'confirm' | 'sending' | 'accepted' | 'reachable' | 'unknown' | 'denied' | 'unavailable' | 'blocked';

// A status response can come from the original process. Even after an outage,
// it proves reachability only, not a new process, restored settings or playout.
export function RestartEngineButton(): JSX.Element {
  const [phase, setPhase] = useState<Phase>('idle');
  const active = useRef<AbortController | null>(null);
  useEffect(() => (): void => { active.current?.abort(); }, []);

  async function restart(): Promise<void> {
    if (active.current !== null) return;
    const controller = new AbortController();
    active.current = controller;
    const { signal } = controller;
    const timeout = window.setTimeout(() => { controller.abort(); }, 180_000);
    let timer: number | undefined;
    setPhase('sending');
    try {
      const api = createApiClient();
      const { response, data } = await api.POST('/api/v1/commands/restart', { signal, redirect: 'error' });
      if (response.status === 401 || response.status === 403) { setPhase('denied'); return; }
      if (response.status === 503) { setPhase('unavailable'); return; }
      if (response.status === 409 || response.status === 423) { setPhase('blocked'); return; }
      if (response.status !== 202 || data?.kind !== 'restart' || !data.operation_id) { setPhase('unknown'); return; }
      setPhase('accepted');
      let disconnected = false;
      while (!signal.aborted) {
        await new Promise<void>((resolve) => { timer = window.setTimeout(resolve, 1000); });
        signal.throwIfAborted();
        try {
          const status = await api.GET('/api/v1/config/boot-model', { signal, cache: 'no-store', redirect: 'error' });
          if (status.response.status === 401 || status.response.status === 403) break;
          if (status.response.status >= 500) disconnected = true;
          if (disconnected && status.response.ok && typeof status.data?.resumed === 'boolean') {
            setPhase('reachable'); return;
          }
        } catch {
          disconnected = true;
        }
      }
      setPhase('unknown');
    } catch {
      // Lost response: never retry a potentially accepted command.
      setPhase('unknown');
    } finally {
      window.clearTimeout(timeout);
      window.clearTimeout(timer);
      active.current = null;
    }
  }

  return (
    <div className="flex min-w-0 flex-wrap items-center gap-2">
      <Button type="button" variant="destructive" className="min-h-12 max-w-full whitespace-normal"
        disabled={phase === 'sending' || phase === 'accepted' || phase === 'unknown' || phase === 'reachable'}
        onClick={(): void => { setPhase('confirm'); }}>
        <Trans>Restart engine</Trans>
      </Button>
      <span aria-live="polite" className="text-sm">
        {phase === 'sending' ? <Trans>Sending restart request…</Trans> : null}
        {phase === 'accepted' ? <Trans>Restart accepted. Waiting for the control connection to return…</Trans> : null}
        {phase === 'reachable' ? <Trans>Control connection restored. Reload and verify program output and audio settings.</Trans> : null}
        {phase === 'unknown' ? <Trans>Restart outcome unknown. Check the engine before another request.</Trans> : null}
        {phase === 'denied' ? <Trans>Sign in as an unrestricted administrator to restart the engine.</Trans> : null}
        {phase === 'unavailable' ? <Trans>Supervised restart is unavailable on this engine.</Trans> : null}
        {phase === 'blocked' ? <Trans>Restart blocked. Check the engine status and configuration.</Trans> : null}
      </span>
      <Dialog open={phase === 'confirm'} onOpenChange={(open): void => {
        if (!open && active.current === null) setPhase('idle');
      }}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle><Trans>Restart the engine?</Trans></DialogTitle>
            <DialogDescription>
              <Trans>This interrupts program output for everyone. An unrestricted administrator must confirm. The supervisor must restart the engine. Live sources may take longer to reconnect.</Trans>
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button type="button" variant="outline" onClick={(): void => { setPhase('idle'); }}><Trans>Cancel</Trans></Button>
            <Button type="button" variant="destructive" onClick={(): void => { void restart(); }}><Trans>Restart now</Trans></Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  );
}
