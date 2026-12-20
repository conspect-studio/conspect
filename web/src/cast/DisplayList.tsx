// "Your displays": every engine cast session as one row — name, feed,
// auto-reconnect, plain status (with a live reconnect countdown) and the
// actions that make sense for that status. Stop/cancel go through a confirm
// the page owns; this component only reports intent.
import { useEffect, useState } from 'react';
import type { JSX } from 'react';
import { Trans, useLingui } from '@lingui/react/macro';
import { Monitor } from 'lucide-react';

import type { CastSession } from '../api/cast-sessions';
import { Button } from '../components/ui/button';
import {
  displayStatus,
  feedLabelOf,
  problemSentence,
  retryReason,
  retrySeconds,
  sessionName,
  statusGlyph,
  statusLabel,
} from './castDisplays';
import type { DisplayStatus } from './castDisplays';

export interface DisplayListProps {
  readonly sessions: readonly CastSession[];
  readonly feedOptions: readonly { readonly key: string; readonly label: string }[];
  readonly stopping: boolean;
  readonly onSettings: (session: CastSession) => void;
  readonly onStop: (session: CastSession) => void;
  readonly onCastAgain: (session: CastSession) => void;
}

const STATUS_TONE: Record<DisplayStatus, string> = {
  playing: 'text-status-live',
  starting: 'text-muted-foreground',
  retrying: 'text-status-reconnecting',
  busy: 'text-status-reconnecting',
  paused: 'text-status-reconnecting',
  problem: 'text-status-nosignal',
  stopped: 'text-muted-foreground',
};

/** A once-a-second clock, only while `active` (the reconnect countdowns). */
function useTicker(active: boolean): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (!active) return undefined;
    const first = setTimeout(() => { setNow(Date.now()); }, 0);
    const timer = setInterval(() => { setNow(Date.now()); }, 1000);
    return (): void => { clearTimeout(first); clearInterval(timer); };
  }, [active]);
  return now;
}

export function DisplayList({ sessions, feedOptions, stopping, onSettings, onStop, onCastAgain }: DisplayListProps): JSX.Element {
  const { t } = useLingui();
  const now = useTicker(sessions.some((s) => s.retry !== null && s.retry !== undefined));
  return (
    <ul aria-label={t`Your displays`} className="divide-y overflow-hidden rounded-xl border bg-card">
      {sessions.map((session) => {
        const status = displayStatus(session);
        const name = sessionName(session);
        const retry = session.retry ?? null;
        const feed = feedLabelOf(session.feed, feedOptions);
        const seconds = retry === null ? 0 : retrySeconds(retry, now);
        const headline = retry !== null && status === 'retrying'
          ? seconds > 0 ? t`Retry in ${seconds}s` : t`Reconnecting…`
          : status === 'busy'
            ? t`Paused · Display in use`
            : statusLabel(status);
        const canCastAgain = (status === 'stopped' || status === 'problem') && session.feed !== null && session.feed !== undefined;
        const live = status === 'playing' || status === 'starting' || status === 'paused';
        return (
          <li key={session.id} className="grid gap-3 p-4 lg:grid-cols-[minmax(0,1fr)_minmax(0,1.2fr)_minmax(20rem,1fr)] lg:items-center lg:gap-5">
            <div className="flex min-w-0 items-start gap-3">
              <Monitor aria-hidden="true" className="mt-1 size-6 shrink-0 text-muted-foreground" />
              <div className="min-w-0">
                <p lang="" dir="auto" className="truncate text-start font-semibold [text-align:start]">{name}</p>
                {feed !== null ? <p className="text-sm text-muted-foreground" lang="" dir="auto">{feed}</p> : null}
                {session.maintain === true ? (
                  <span className="mt-1 inline-block rounded-full border px-2 py-0.5 text-xs"><Trans>Auto-reconnect on</Trans></span>
                ) : (
                  <p className="text-sm text-muted-foreground"><Trans>No auto-reconnect</Trans></p>
                )}
              </div>
            </div>
            <div className="min-w-0 text-sm">
              <p className={`font-semibold ${STATUS_TONE[status]}`}>
                <span aria-hidden="true">{statusGlyph(status)}</span>{' '}
                <span role={retry !== null ? 'timer' : undefined}>{headline}</span>
              </p>
              {retry !== null ? (
                <>
                  <p className="text-muted-foreground">{status === 'busy' ? <Trans>Another app is playing. We’ll check again in {seconds}s and resume when free.</Trans> : retryReason(retry)}</p>
                  <p className="text-muted-foreground"><Trans>Keeps trying · attempt {retry.attempt}</Trans></p>
                </>
              ) : status === 'problem' ? (
                <p className="text-muted-foreground" lang="" dir="auto">{problemSentence(session)}</p>
              ) : status === 'stopped' ? (
                <p className="text-muted-foreground"><Trans>Stopped at the display</Trans></p>
              ) : null}
            </div>
            <div className="flex flex-wrap gap-2 md:justify-end">
              {live ? (
                <Button variant="outline" className="min-h-11 flex-1 md:flex-none" aria-label={t`Cast settings: ${name}`} onClick={(): void => { onSettings(session); }}>
                  <Trans>Cast settings</Trans>
                </Button>
              ) : (
                <Button variant="outline" className="min-h-11 flex-1 md:flex-none" aria-label={t`Details: ${name}`} onClick={(): void => { onSettings(session); }}>
                  <Trans>Details</Trans>
                </Button>
              )}
              {canCastAgain ? (
                <Button variant="outline" className="min-h-11 flex-1 md:flex-none" aria-label={t`Cast again: ${name}`} onClick={(): void => { onCastAgain(session); }}>
                  <Trans>Cast again</Trans>
                </Button>
              ) : null}
              <Button variant="outline" className="min-h-11 flex-1 md:flex-none" disabled={stopping} aria-label={retry !== null ? t`Cancel retries: ${name}` : status === 'stopped' ? t`Remove: ${name}` : t`Stop: ${name}`} onClick={(): void => { onStop(session); }}>
                {retry !== null ? <Trans>Cancel retries…</Trans> : status === 'stopped' ? <Trans>Remove…</Trans> : <Trans>Stop…</Trans>}
              </Button>
            </div>
          </li>
        );
      })}
    </ul>
  );
}
