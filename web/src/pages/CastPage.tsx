// Cast — show a feed on one or more displays (Google Cast / Chromecast).
//
// Three views in one route:
//   * overview  — "Your displays": every engine session with plain status, a
//     live reconnect countdown and per-row actions (`../cast/DisplayList`).
//   * start     — choose one feed, one or more displays, optional auto-reconnect.
//   * browser   — "Cast from this browser" (`../cast/BrowserCastSection`).
// The engine owns engine sessions (ADR-M011): they continue after this page
// closes. The session list is polled; retries carry their own countdown.
import { useEffect, useMemo, useState } from 'react';
import type { JSX } from 'react';
import { Plural, Trans, useLingui } from '@lingui/react/macro';
import { useQueryClient } from '@tanstack/react-query';
import { useLocation } from 'react-router-dom';

import {
  useCastSessions,
  useStartCastSession,
  useStopCastSession,
} from '../api/cast-sessionsQueries';
import type { CastSession } from '../api/cast-sessionsQueries';
import { castRefusalSentence, problemReason } from '../api/castStreams';
import { OperationApiError } from '../api/operations';
import { feedFromKey } from '../api/outputRouting';
import { BrowserCastSection } from '../cast/BrowserCastSection';
import { CastFeedPicker, useFeedOptions } from '../cast/CastFeedPicker';
import { displayStatus, unescapeDnsName, sessionName, feedLabelOf } from '../cast/castDisplays';
import { DisplayList } from '../cast/DisplayList';
import { DisplaySettingsDialog } from '../cast/DisplaySettingsDialog';
import { feedKey } from '../api/outputRouting';
import { PageHeader } from '../components/PageHeader';
import { Button } from '../components/ui/button';
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from '../components/ui/dialog';
import { Input } from '../components/ui/input';
import { Label } from '../components/ui/label';
import { toast } from '../components/ui/use-toast';
import { scanDevices } from '../devices/api';
import { DISCOVERY_INVENTORY_QUERY_KEY, useDiscoveredInventory } from '../devices/queries';

type View = 'overview' | 'start' | 'browser';

/** A display the operator can pick: discovered on the network, or typed in by address. */
interface Candidate {
  readonly key: string;
  /** The display's stable id. Without one the engine can only use the address. */
  readonly receiverId?: string;
  /** The display advertises an id that does not single it out: never offer its address instead. */
  readonly unidentified?: boolean;
  readonly name: string;
  readonly address: string;
  readonly model: string | null;
}

export function CastPage(): JSX.Element {
  const location = useLocation();
  const [castAgain, setCastAgain] = useState<CastSession | null>(null);
  const initial = new URLSearchParams(location.search);
  const initialFeed = initial.get('feed');
  const [view, setView] = useState<View>(initialFeed !== null ? 'start' : initial.get('view') === 'browser' ? 'browser' : 'overview');
  const [feedKeyState, setFeedKey] = useState(initialFeed ?? 'bus:program');
  // Same-page navigation (the launcher while already on /cast): every
  // navigation re-applies an explicit ?feed= or ?view=browser; a bare /cast
  // is the overview.
  const [handledNav, setHandledNav] = useState(location.key);
  if (handledNav !== location.key) {
    setHandledNav(location.key);
    const params = new URLSearchParams(location.search);
    const feedParam = params.get('feed');
    if (feedParam !== null) { setFeedKey(feedParam); setCastAgain(null); setView('start'); }
    else if (params.get('view') === 'browser') setView('browser');
    else setView('overview');
  }
  const sessions = useCastSessions();
  const stop = useStopCastSession();
  const { t } = useLingui();
  const feedOptions = useFeedOptions();
  const [settings, setSettings] = useState<CastSession | null>(null);
  const [pendingStop, setPendingStop] = useState<CastSession | null>(null);
  const live: readonly CastSession[] = useMemo(() => sessions.data ?? [], [sessions.data]);

  const confirmStop = (): void => {
    const target = pendingStop;
    if (target === null) return;
    setPendingStop(null);
    stop.mutate(target.id, {
      onSuccess: (): void => { toast({ title: t`Stopped` }); },
      onError: (error): void => { toast({ title: t`Could not stop the cast`, description: error.message, variant: 'destructive' }); },
    });
  };

  if (view === 'start') {
    return (
      <StartView
        feedOptions={feedOptions}
        feedKeyValue={feedKeyState}
        onFeed={setFeedKey}
        sessions={live}
        previous={castAgain}
        onDone={(): void => { setCastAgain(null); setView('overview'); }}
      />
    );
  }
  if (view === 'browser') {
    return (
      <>
        <PageHeader
          title={<Trans>Cast from this browser</Trans>}
          description={<Trans>If you close this page, you may lose control of playback.</Trans>}
          actions={<Button variant="outline" className="min-h-11" onClick={(): void => { setView('overview'); }}><Trans>Back to Cast</Trans></Button>}
        />
        <BrowserCastSection />
      </>
    );
  }

  const stopName = pendingStop === null ? '' : sessionName(pendingStop);
  const stopFeed = pendingStop === null ? null : feedLabelOf(pendingStop.feed, feedOptions);
  const cancellingRetries = pendingStop?.retry !== null && pendingStop?.retry !== undefined;
  const removing = pendingStop !== null && !cancellingRetries && (pendingStop.player_state === 'idle' || pendingStop.player_state === 'no-media');
  return (
    <>
      <PageHeader
        title={<Trans>Cast</Trans>}
        description={<Trans>The engine controls these displays, even when you close this page.</Trans>}
        actions={<Button className="min-h-11" onClick={(): void => { setCastAgain(null); setView('start'); }}><Trans>Start a cast</Trans></Button>}
      />
      <section aria-labelledby="cast-displays" className="mb-6 grid gap-3">
        <h2 id="cast-displays" className="text-lg font-semibold"><Trans>Your displays</Trans></h2>
        {sessions.isPending ? (
          <div role="status" aria-live="polite" className="rounded-xl border bg-card p-6 text-sm text-muted-foreground">
            <Trans>Loading your displays…</Trans>
          </div>
        ) : sessions.isError ? (
          <div role="alert" className="grid gap-3 rounded-xl border border-destructive bg-card p-6 text-sm">
            <p><Trans>We couldn’t load your displays.</Trans> <span className="text-muted-foreground">{sessions.error.message}</span></p>
            <p><Trans>Playback may continue. Try again to refresh display status.</Trans></p>
            <Button variant="outline" className="min-h-11 w-fit" onClick={(): void => { void sessions.refetch(); }}><Trans>Try again</Trans></Button>
          </div>
        ) : live.length === 0 ? (
          <EmptyDisplays onStart={(): void => { setView('start'); }} />
        ) : (
          <DisplayList
            sessions={live}
            feedOptions={feedOptions}
            stopping={stop.isPending}
            onSettings={setSettings}
            onStop={setPendingStop}
            onCastAgain={(session): void => {
              setCastAgain(session);
              if (session.feed !== null && session.feed !== undefined) setFeedKey(feedKey(session.feed));
              setView('start');
            }}
          />
        )}
      </section>
      <div className="flex flex-wrap items-center justify-between gap-3 text-sm">
        <p className="text-muted-foreground">
          {live.length === 0 ? <Trans>Try your browser if the engine can’t find your display.</Trans> : <Trans>Stop ends playback on the display and cancels retries.</Trans>}
        </p>
        <Button variant="link" className="min-h-11" onClick={(): void => { setView('browser'); }}><Trans>Cast from this browser →</Trans></Button>
      </div>

      <DisplaySettingsDialog session={live.find((s) => s.id === settings?.id) ?? null} onClose={(): void => { setSettings(null); }} />

      <Dialog open={pendingStop !== null} onOpenChange={(open): void => { if (!open) setPendingStop(null); }}>
        <DialogContent className="max-h-[90dvh] w-[calc(100%-2rem)] overflow-y-auto rounded-xl [overflow-wrap:anywhere]">
          <DialogHeader>
            <DialogTitle>
              {cancellingRetries ? <Trans>Cancel retries for <span lang="" dir="auto">{stopName}</span>?</Trans> : removing ? <Trans>Remove <span lang="" dir="auto">{stopName}</span>?</Trans> : <Trans>Stop casting to <span lang="" dir="auto">{stopName}</span>?</Trans>}
            </DialogTitle>
            <DialogDescription>
              {cancellingRetries ? <Trans>The engine will stop trying to reconnect this display. Other displays are unaffected.</Trans> : removing
                ? <Trans>This removes the display from the list.</Trans>
                : stopFeed !== null
                  ? <Trans>This ends {stopFeed} on this display and cancels automatic retries. Other displays stay on air.</Trans>
                  : <Trans>This ends playback on this display and cancels automatic retries. Other displays stay on air.</Trans>}
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button variant="outline" className="min-h-11" onClick={(): void => { setPendingStop(null); }}>
              {cancellingRetries ? <Trans>Keep trying</Trans> : removing ? <Trans>Cancel</Trans> : <Trans>Keep playing</Trans>}
            </Button>
            <Button variant="destructive" className="min-h-11 bg-red-800 text-white hover:bg-red-900" onClick={confirmStop}>
              {removing ? <Trans>Remove</Trans> : cancellingRetries ? <Trans>Cancel retries</Trans> : <Trans>Stop casting</Trans>}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </>
  );
}

function EmptyDisplays({ onStart }: { readonly onStart: () => void }): JSX.Element {
  return (
    <div className="rounded-xl border bg-card p-8 text-center">
      <p className="font-semibold"><Trans>No displays yet</Trans></p>
      <p className="mx-auto mt-1 max-w-md text-sm text-muted-foreground">
        <Trans>Start a cast to show a feed on a TV or display on your network.</Trans>
      </p>
      <Button className="mt-4 min-h-11" onClick={onStart}><Trans>Start a cast</Trans></Button>
    </div>
  );
}

function StartView({
  feedOptions,
  feedKeyValue,
  onFeed,
  sessions,
  previous,
  onDone,
}: {
  readonly feedOptions: ReturnType<typeof useFeedOptions>;
  readonly feedKeyValue: string;
  readonly onFeed: (key: string) => void;
  readonly sessions: readonly CastSession[];
  readonly previous: CastSession | null;
  readonly onDone: () => void;
}): JSX.Element {
  const { t } = useLingui();
  const queryClient = useQueryClient();
  const discovery = useDiscoveredInventory();
  const start = useStartCastSession();
  const stop = useStopCastSession();
  const presetAddress = previous?.address ?? null;
  // The previous display stays selectable after its discovery row expires.
  const preset: Candidate | null = previous === null ? null : {
    ...(previous.receiver_id ? { key: `receiver:${previous.receiver_id}`, receiverId: previous.receiver_id } : { key: `addr:${previous.address}` }),
    address: previous.address,
    name: sessionName(previous),
    model: null,
  };
  const [scanPending, setScanPending] = useState(true);
  const [scan, setScan] = useState(0);
  const [scanError, setScanError] = useState<string | null>(null);
  const [manual, setManual] = useState<Candidate[]>(preset === null ? [] : [preset]);
  const [selected, setSelected] = useState<string[]>(preset === null ? [] : [preset.key]);
  const [maintain, setMaintain] = useState(previous?.maintain === true);
  const [adding, setAdding] = useState(false);
  const [address, setAddress] = useState(presetAddress ?? '');
  const [addName, setAddName] = useState('');
  const [pending, setPending] = useState(false);
  const [failures, setFailures] = useState<string[]>([]);

  useEffect(() => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    let live = true;
    scanDevices()
      .then((accepted) => {
        if (!live) return;
        timer = setTimeout(() => {
          setScanPending(false);
          void queryClient.invalidateQueries({ queryKey: DISCOVERY_INVENTORY_QUERY_KEY });
        }, Math.min(Math.max(accepted.budget_ms, 500), 15_000) + 250);
      })
      .catch((error: unknown) => {
        if (!live) return;
        setScanPending(false);
        setScanError(error instanceof Error ? error.message : t`Could not start the search`);
      });
    return (): void => {
      live = false;
      if (timer !== undefined) clearTimeout(timer);
    };
  }, [queryClient, scan, t]);

  const feedValue = feedOptions.find((o) => o.key === feedKeyValue)?.key ?? feedOptions[0]?.key ?? 'bus:program';
  const feedLabel = feedOptions.find((o) => o.key === feedValue)?.label ?? '';
  const discovered: Candidate[] = useMemo(
    () => {
      const services = (discovery.data ?? []).filter((service) => service.driverKind === 'cast');
      const ids = services.map((service) => service.txt.id?.toLowerCase());
      return services.map((service, index) => {
        const id = ids[index];
        const identity = id === undefined
          ? { key: `addr:${service.primaryAddress}` }
          : /^[0-9a-f]{32}$/.test(id) && ids.indexOf(id) === ids.lastIndexOf(id)
            ? { key: `receiver:${id}`, receiverId: id }
            : { key: `unidentified:${service.key}`, unidentified: true };
        return {
          ...identity,
          name: unescapeDnsName(service.txt.fn ?? service.name),
          address: service.primaryAddress,
          model: service.txt.md === undefined ? null : unescapeDnsName(service.txt.md),
        };
      });
    },
    [discovery.data],
  );
  // An address can move to another display, so it decides only when one side has no id.
  const same = (a: { readonly receiverId?: string | null | undefined; readonly address: string }, b: Candidate): boolean =>
    a.receiverId != null && b.receiverId !== undefined ? a.receiverId === b.receiverId : a.address === b.address;
  // A row without an id never stands in for a display that is known by its id.
  const replaces = (d: Candidate, m: Candidate): boolean =>
    d.unidentified !== true && (m.receiverId === undefined || d.receiverId !== undefined) && same(d, m);
  const candidates = [...discovered, ...manual.filter((m) => !discovered.some((d) => replaces(d, m)))];
  const casting = (c: Candidate): boolean => sessions.some((s) => s.ended !== true && same({ receiverId: s.receiver_id, address: s.address }, c) && (previous?.id !== s.id || !['problem', 'stopped'].includes(displayStatus(s))));
  // Discovery can replace a display chosen by address with its identified row: the choice goes with it.
  const keysOf = (c: Candidate): readonly string[] => [c.key, ...manual.filter((m) => replaces(c, m)).map((m) => m.key)];
  const isSelected = (c: Candidate): boolean => keysOf(c).some((key) => selected.includes(key));
  const chosen = candidates.filter((c) => isSelected(c) && c.unidentified !== true && !casting(c));
  const feed = feedFromKey(feedValue);

  const addManual = (): void => {
    const trimmed = address.trim();
    if (trimmed === '') {
      toast({ title: t`Enter the display’s address`, variant: 'destructive' });
      return;
    }
    const key = candidates.find((c) => c.unidentified !== true && c.address === trimmed)?.key ?? `addr:${trimmed}`;
    if (!candidates.some((c) => c.key === key)) {
      setManual((current) => [...current, { key, name: addName.trim() === '' ? trimmed : addName.trim(), address: trimmed, model: null }]);
    }
    setSelected((current) => (current.includes(key) ? current : [...current, key]));
    setAddress('');
    setAddName('');
    setAdding(false);
  };

  const submit = async (): Promise<void> => {
    if (pending || feed === undefined || chosen.length === 0) return;
    setPending(true);
    setFailures([]);
    const retry: string[] = [];
    const errors: string[] = [];
    let replaced = previous === null || !sessions.some((s) => s.id === previous.id);
    // One at a time so the first take settles before other displays share its encoder.
    for (const candidate of chosen) {
      try {
        if (previous !== null && same({ receiverId: previous.receiver_id, address: previous.address }, candidate) && !replaced) {
          await stop.mutateAsync(previous.id);
          replaced = true;
        }
        await start.mutateAsync({ address: candidate.address, ...(candidate.receiverId === undefined ? {} : { receiver_id: candidate.receiverId }), name: candidate.name, feed, ...(maintain ? { maintain: true } : {}) });
      } catch (error) {
        retry.push(candidate.key);
        // The server knows why no cast output is usable (for example its directory).
        const why = problemReason(error) === 'cast-unavailable' && error instanceof OperationApiError ? error.detail : undefined;
        errors.push([`${candidate.name}: ${castRefusalSentence(error)}`, ...(why === undefined ? [] : [why])].join(' '));
      }
    }
    setPending(false);
    setSelected(retry);
    setFailures(errors);
    if (errors.length === 0) onDone();
    else if (retry.length < chosen.length) toast({ title: t`Some displays started`, description: t`Fix the others below and try again.` });
  };

  return (
    <>
      <PageHeader
        title={<Trans>Start a cast</Trans>}
        description={<Trans>Select one feed and one or more displays.</Trans>}
        actions={<Button variant="outline" className="min-h-11" onClick={onDone}><Trans>Back to Cast</Trans></Button>}
      />
      <section aria-labelledby="cast-feed" className="mb-6 grid gap-2">
        <h2 id="cast-feed" className="text-lg font-semibold"><Trans>Feed</Trans></h2>
        <CastFeedPicker options={feedOptions} value={feedValue} label={t`Feed to show`} onChange={onFeed} />
      </section>

      <section aria-labelledby="cast-pick" className="mb-4 grid gap-2">
        <div className="flex items-center justify-between gap-2">
          <h2 id="cast-pick" className="font-semibold"><Trans>Displays · <Plural value={chosen.length} one="# selected" other="# selected" /></Trans></h2>
          <Button variant="link" className="min-h-11" disabled={scanPending} onClick={(): void => { setScanPending(true); setScanError(null); setScan((n) => n + 1); }}>
            {scanPending ? <Trans>Searching…</Trans> : <Trans>Rescan</Trans>}
          </Button>
        </div>
        {scanPending ? <p role="status" className="text-sm text-muted-foreground"><Trans>Searching the network…</Trans></p> : null}
        {scanError !== null ? <p role="alert" className="text-sm text-destructive"><Trans>Could not search the network.</Trans> {scanError}</p> : null}
        {discovery.isError ? (
          <p role="alert" className="text-sm text-destructive"><Trans>We couldn’t load the list of displays.</Trans> {discovery.error.message}</p>
        ) : candidates.length === 0 ? (
          discovery.isPending || scanPending ? null : (
            <div className="rounded-xl border bg-card p-6 text-center text-sm">
              <p className="font-semibold"><Trans>No displays found</Trans></p>
              <p className="text-muted-foreground"><Trans>Check that your display is on and reachable from the engine. If it is on another network, add its address.</Trans></p>
            </div>
          )
        ) : (
          <ul aria-label={t`Displays on the network`} className="divide-y overflow-hidden rounded-xl border bg-card">
            {candidates.map((c) => {
              const busy = casting(c);
              const unidentified = c.unidentified === true;
              return (
                <li key={c.key}>
                  <label className="flex min-h-14 items-center gap-4 px-4 py-2">
                    <input
                      type="checkbox"
                      className="size-5 shrink-0 accent-primary"
                      aria-labelledby={`${c.key}-name`}
                      checked={isSelected(c) && !busy}
                      disabled={pending || busy || unidentified}
                      onChange={(event): void => {
                        setSelected((current) => (event.target.checked ? [...current, c.key] : current.filter((k) => !keysOf(c).includes(k))));
                      }}
                    />
                    <span className="min-w-0 flex-1">
                      <span id={`${c.key}-name`} lang="" dir="auto" className="block truncate font-medium">{c.name}</span>
                      {c.model !== null ? <span lang="" dir="auto" className="block truncate text-xs text-muted-foreground">{c.model}</span> : null}
                    </span>
                    <span className="text-sm text-muted-foreground">{unidentified ? <Trans>Identity conflict</Trans> : busy ? <Trans>Already casting</Trans> : <Trans>Available</Trans>}</span>
                  </label>
                </li>
              );
            })}
          </ul>
        )}
        <div>
          <Button variant="link" className="min-h-11 px-0" aria-expanded={adding} onClick={(): void => { setAdding((v) => !v); }}>
            <span aria-hidden="true">{adding ? '−' : '+'}</span> <Trans>Add by address</Trans>
          </Button>
          {adding ? (
            <div className="grid gap-3 rounded-xl border bg-card p-4 sm:grid-cols-[1fr_1fr_auto] sm:items-end">
              <div className="grid gap-1.5">
                <Label htmlFor="cast-address"><Trans>Display address</Trans></Label>
                <Input id="cast-address" value={address} placeholder="[2001:db8::5]:8009" onChange={(e): void => { setAddress(e.target.value); }} />
              </div>
              <div className="grid gap-1.5">
                <Label htmlFor="cast-name"><Trans>Name (optional)</Trans></Label>
                <Input id="cast-name" value={addName} placeholder={t`e.g. Lobby TV`} onChange={(e): void => { setAddName(e.target.value); }} />
              </div>
              <Button variant="outline" className="min-h-11" onClick={addManual}><Trans>Add display</Trans></Button>
            </div>
          ) : null}
        </div>
      </section>

      <section className="mb-6 rounded-xl border bg-card p-4">
        <div className="flex items-start gap-3">
          <input id="cast-maintain" aria-describedby="cast-maintain-help" type="checkbox" className="mt-1 size-5 accent-primary" checked={maintain} disabled={pending} onChange={(e): void => { setMaintain(e.target.checked); }} />
          <span>
            <Label htmlFor="cast-maintain" className="block font-semibold"><Trans>Reconnect automatically</Trans></Label>
            <span id="cast-maintain-help" className="block text-sm text-muted-foreground"><Trans>Reconnect after a network loss, a display stop or an engine restart. Wait if another app is playing.</Trans></span>
            <span className="block text-sm text-muted-foreground"><Trans>Off by default. Stop cancels retries.</Trans></span>
          </span>
        </div>
      </section>

      {chosen.length === 0 && <p className="mb-2 text-sm text-muted-foreground"><Trans>Select a display to start casting.</Trans></p>}
      {failures.map((failure) => <p key={failure} role="alert" className="mb-2 text-sm text-destructive">{failure}</p>)}
      <div className="flex flex-wrap justify-between gap-3">
        <Button variant="outline" className="min-h-11" onClick={onDone}><Trans>Cancel</Trans></Button>
        <Button className="min-h-11" disabled={pending || chosen.length === 0 || feed === undefined} onClick={(): void => { void submit(); }}>
          {pending ? <Trans>Starting…</Trans> : <Trans>Cast {feedLabel} to <Plural value={chosen.length} one="# display" other="# displays" /></Trans>}
        </Button>
      </div>
    </>
  );
}
