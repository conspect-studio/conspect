// "Cast from this browser": this Chrome/Edge is the Cast sender; the TV
// fetches a token URL (`/cast/<token>/master.m3u8`) the engine serves from a
// cast output. Shows a feed picker + Cast, the running cast's card, and the
// states that block casting (unsupported browser, no cast output).
import { useState } from 'react';
import type { JSX } from 'react';
import { Trans, useLingui } from '@lingui/react/macro';

import { Button } from '../components/ui/button';
import { Input } from '../components/ui/input';
import { useStartCastSession } from '../api/cast-sessionsQueries';
import { useCastConfig } from '../api/castStreamsQueries';
import { feedFromKey } from '../api/outputRouting';
import { ActiveCastCard } from './ActiveCastCard';
import { CastButton } from './CastButton';
import { formatAgo, readRecents } from './castFormat';
import { unescapeDnsName } from './castDisplays';
import { CastFeedPicker, useFeedOptions } from './CastFeedPicker';
import { useCastController, useCastReceiver, useCastSnapshot } from './CastProvider';
import type { CastTarget } from './castController';

const CONFIG_SNIPPET = `[[outputs]]
kind = "cast"
id = "cast-1"`;

export function BrowserCastSection(): JSX.Element {
  const { t, i18n } = useLingui();
  const [recents] = useState(readRecents);
  const [nowMs] = useState(() => Date.now());
  const receiver = useCastReceiver();
  const config = useCastConfig(5_000, receiver.supported);
  const options = useFeedOptions();
  const [selected, setSelected] = useState('bus:program');
  const option = options.find((o) => o.key === selected) ?? options[0];
  const feed = option === undefined ? undefined : feedFromKey(option.key);
  const target: CastTarget | null =
    option === undefined || feed === undefined ? null : { key: `feed:${option.key}`, name: option.label, feed };
  const { status } = useCastSnapshot();
  const casting = status !== 'idle';
  const controller = useCastController();
  const join = useStartCastSession();
  const [address, setAddress] = useState('');
  const [message, setMessage] = useState<string | null>(null);
  const insecure = window.location.protocol !== 'https:';

  return (
    <section aria-labelledby="cast-browser" className="mb-8 grid min-w-0 max-w-full grid-cols-1 gap-3 [overflow-wrap:anywhere]">
      <h2 id="cast-browser" className="sr-only">
        <Trans>Cast from this browser</Trans>
      </h2>
      <p className="text-sm text-muted-foreground">
        <Trans>
          This browser sends the video; the display fetches it from this server over HTTPS, so the display must be
          able to reach this address.
        </Trans>
      </p>
      <p className="sr-only" data-testid="cast-desk-hint">
        <Trans>Tip: the Program and Preview monitors on the desk have their own Cast buttons.</Trans>
      </p>
      {insecure ? (
        <p role="alert" className="flex items-start gap-2 rounded-md border-2 border-destructive bg-destructive/15 px-3 py-2 text-sm font-medium text-foreground">
          <span aria-hidden="true">⚠</span><Trans>This page is not served over HTTPS. A TV only plays an HTTPS address with a valid certificate.</Trans>
        </p>
      ) : null}
      {!receiver.supported ? (
        <p role="status" className="text-sm">
          <Trans>Cast needs Chrome or Edge on a computer or Android.</Trans>
        </p>
      ) : config.isPending ? (
        <p role="status" aria-live="polite" className="text-sm text-muted-foreground">
          <Trans>Loading the cast settings…</Trans>
        </p>
      ) : config.isError ? (
        <p role="alert" className="text-sm text-destructive">
          <Trans>Could not load the cast settings:</Trans> {config.error.message}{' '}
          <Trans>Check that the engine is reachable, then reload this page.</Trans>
        </p>
      ) : config.data.outputs.length === 0 ? (
        <div className="grid gap-2 rounded-md border border-dashed p-4 text-sm">
          <p>
            <Trans>
              No cast output is configured. Browser casting plays from a cast output: add one to the engine
              configuration and restart the engine.
            </Trans>
          </p>
          <pre className="w-fit rounded bg-muted p-2 text-xs" aria-label={t`Configuration snippet`}>
            <code>{CONFIG_SNIPPET}</code>
          </pre>
        </div>
      ) : (
        <>
          {receiver.appId === null ? (
            <p role="alert" className="text-sm text-destructive">
              <Trans>
                The engine did not report a Cast receiver app id, so casting is disabled. Set the receiver app id in the
                engine configuration; Conspect never falls back to Google&apos;s Default Media Receiver.
              </Trans>
            </p>
          ) : (
            <p role="note" className="text-sm text-muted-foreground">
              <Trans>Receiver: Conspect ({receiver.appId})</Trans>
            </p>
          )}
          <div className={`flex flex-wrap items-end gap-3 ${casting ? 'hidden' : ''}`}>
            <div className="min-w-64">
              <CastFeedPicker
                options={options}
                value={option?.key ?? 'bus:program'}
                label={t`What to cast`}
                onChange={(key): void => {
                  setSelected(key);
                }}
              />
            </div>
            {target !== null ? <CastButton target={target} /> : null}
          </div>
          {recents.length > 0 ? (
            <p className="text-xs text-muted-foreground" data-testid="cast-recents">
              <Trans>Recent:</Trans>{' '}
              {recents.slice(0, 3).map((r) => `${r.device === '' ? t`TV` : unescapeDnsName(r.device)} (${r.target}, ${formatAgo(r.atMs, nowMs, i18n.locale)})`).join(' · ')}
            </p>
          ) : null}
          {status === 'playing' || status === 'buffering' ? (
            <div className="grid min-w-0 grid-cols-1 gap-2 rounded-md border p-3">
              <p className="font-semibold"><Trans>Let the engine take control</Trans></p>
              <p className="text-sm text-muted-foreground"><Trans>The engine checks the display first. If it cannot connect, this browser stays in control. Leave the address blank to use the display’s last report.</Trans></p>
              <Input aria-label={t`Display address for the engine`} placeholder={t`Optional display address`} value={address} onChange={(event) => { setAddress(event.target.value); }} />
              <Button variant="outline" disabled={join.isPending} onClick={() => {
                setMessage(null);
                void controller.handoff(join.mutateAsync, address).then(() => {
                  setMessage(t`The engine now controls this display. See Your displays.`);
                }).catch((error: unknown) => { setMessage(error instanceof Error ? error.message : t`Could not transfer control.`); });
              }}>{join.isPending ? <Trans>Checking the receiver…</Trans> : <Trans>Continue after I close this page</Trans>}</Button>
            </div>
          ) : null}
          {message !== null ? <p role="status">{message}</p> : null}
          <ActiveCastCard options={options} outputs={config.data.outputs} shortcuts />
        </>
      )}
      <p className="text-xs text-muted-foreground">
        <Trans>
          Google Cast and Chromecast are trademarks of Google LLC. This project is independent and not affiliated
          with or endorsed by Google.
        </Trans>
      </p>
    </section>
  );
}
