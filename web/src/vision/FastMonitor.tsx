import { useCallback, useEffect, useRef, useState } from 'react';
import { useLingui } from '@lingui/react/macro';
import type { JSX } from 'react';
import { Trans } from '@lingui/react/macro';
import { Button } from '../components/ui/button';
import { Input } from '../components/ui/input';
import { fastInspect, monitorSave, monitorStart, monitorStatus, monitorStop } from './api';
import type { FastProfile, FastResult } from './api';

const profiles: FastProfile[] = ['live', 'news', 'sport', 'people', 'compliance'];

function LiveFrame({ result, preview }: { result?: FastResult | undefined; preview?: Blob | undefined }): JSX.Element | null {
  const { t } = useLingui();
  const image = useRef<HTMLImageElement>(null);
  const jpeg = preview ?? result?.jpeg;
  useEffect(() => {
    if (!jpeg || !image.current) return;
    const node = image.current;
    const url = typeof jpeg === 'string' ? `data:image/jpeg;base64,${jpeg}` : URL.createObjectURL(jpeg);
    node.src = url;
    return () => { node.removeAttribute('src'); if (typeof jpeg !== 'string') URL.revokeObjectURL(url); };
  }, [jpeg]);
  if (!jpeg) return null;
  return <div className="relative mt-3 w-full">
    <img ref={image} alt={t`Live vision frame`} className="block h-auto w-full" />
    {result?.latest && <svg className="pointer-events-none absolute inset-0 h-full w-full" viewBox="0 0 1000 1000" preserveAspectRatio="none" aria-hidden="true">
      {result.profile === 'people' && result.latest.people_masks?.map((mask, maskIndex) => {
        const pairs: string[] = [];
        for (let pointIndex = 0; pointIndex + 1 < mask.length; pointIndex += 2) {
          const x = mask[pointIndex]; const y = mask[pointIndex + 1];
          if (x !== undefined && y !== undefined) pairs.push(`${String(x * 1000)},${String(y * 1000)}`);
        }
        const points = pairs.join(' ');
        return points ? <polygon key={`people-mask-${String(maskIndex)}`} points={points} fill="#62e5b4" fillOpacity="0.24" stroke="#62e5b4" strokeOpacity="0.85" strokeWidth="2" /> : null;
      })}
      {result.latest.objects.map((object, i) => {
        const [x1, y1, x2, y2] = object.box;
        const sx = x1 * 1000; const sy = y1 * 1000; const sw = (x2 - x1) * 1000; const sh = (y2 - y1) * 1000;
        return <g key={`${String(object.track_id ?? '')}-${String(i)}`}><rect x={sx} y={sy} width={sw} height={sh} fill="none" stroke="#ffd166" strokeWidth="3"/><text x={sx} y={Math.max(18, sy-4)} fill="#fff" stroke="#111" strokeWidth="4" paintOrder="stroke" fontSize="18">{object.label} {Math.round(object.score*100)}%</text></g>;
      })}
      {result.latest.text.map((text, i) => { const [x1,y1,x2,y2]=text.box; return <rect key={i} x={x1*1000} y={y1*1000} width={(x2-x1)*1000} height={(y2-y1)*1000} fill="none" stroke="#73e0bd" strokeWidth="2" strokeDasharray="6 4"/>; })}
    </svg>}
  </div>;
}

/** Captions refer to an independent frozen picture, never to the monitor's latest PTS. */
function QuickCaption({ source }: { source: string }): JSX.Element {
  const controller = useRef<AbortController | undefined>(undefined);
  const [preview, setPreview] = useState<Blob>();
  const [caption, setCaption] = useState<FastResult>();
  const [busy, setBusy] = useState(false);
  const [failed, setFailed] = useState(false);
  useEffect(() => () => { controller.current?.abort(); }, [source]);
  const describe = async (): Promise<void> => {
    if (controller.current) return;
    const request = new AbortController();
    controller.current = request;
    setBusy(true);
    setFailed(false);
    setCaption(undefined);
    setPreview(undefined);
    try {
      const value = await fastInspect(source, 'describe', '', request.signal, frame => {
        if (!request.signal.aborted) setPreview(frame);
      });
      if (request.signal.aborted) return;
      if (value.latest?.description) setCaption(value);
      else setFailed(true);
    } catch {
      if (!request.signal.aborted) setFailed(true);
    } finally {
      if (controller.current === request) {
        controller.current = undefined;
        setPreview(undefined);
        setBusy(false);
      }
    }
  };
  return <div className="mt-3">
    <Button type="button" variant="outline" disabled={busy} onClick={() => void describe()}>
      <Trans>Quick caption · GPU</Trans>
    </Button>
    {busy && <p role="status"><Trans>Describing a separate snapshot…</Trans></p>}
    {failed && <p role="alert"><Trans>Could not caption this snapshot. Check the input and GPU worker, then try again.</Trans></p>}
    {(preview ?? caption?.latest) && <div className="mt-2 grid gap-3 rounded-md bg-muted p-3 sm:grid-cols-[minmax(0,14rem)_1fr]">
      <LiveFrame result={caption} preview={preview} />
      {caption?.latest && <div>
        <p className="text-sm text-muted-foreground"><Trans>Snapshot caption · verify before use</Trans> · <time dateTime={new Date(caption.latest.utc_ms).toISOString()}>{new Date(caption.latest.utc_ms).toLocaleTimeString()}</time></p>
        <p role="status" className="mt-2 break-words">{caption.latest.description}</p>
        <Button type="button" size="sm" variant="ghost" onClick={() => { setCaption(undefined); }}><Trans>Dismiss caption</Trans></Button>
      </div>}
    </div>}
  </div>;
}

export function FastMonitor({ source }: { source: string }): JSX.Element {
  const { t } = useLingui();
  const [profile, setProfile] = useState<FastProfile>('live');
  const [phrase, setPhrase] = useState('');
  const [result, setResult] = useState<FastResult>();
  const resultRef = useRef<FastResult | undefined>(undefined);
  const [error, setError] = useState<number>();
  const [busy, setBusy] = useState(false);
  const [running, setRunning] = useState(false);
  const [monitoring, setMonitoring] = useState(false);
  const [stopError, setStopError] = useState<number>();
  const [savedId, setSavedId] = useState<number>();
  const [saveError, setSaveError] = useState<number>();
  const [preview, setPreview] = useState<Blob>();
  const [saving, setSaving] = useState(false);
  const epoch = useRef<string | undefined>(undefined);
  const pts = useRef<bigint>(-1n);
  const abort = useRef<AbortController | undefined>(undefined);
  const requestSequence = useRef(0);
  const pollSequence = useRef(0);
  const pollTimer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => { const timer = setInterval(() => { setNow(Date.now()); }, 1000); return () => { clearInterval(timer); }; }, []);
  const accept = useCallback((next: FastResult) => {
    const latest = next.latest;
    const previousLatest = resultRef.current?.latest;
    if (latest) {
      if (epoch.current !== latest.epoch) { epoch.current = latest.epoch; pts.current = -1n; }
      const stamp = BigInt(latest.pts_ns);
      if (stamp < pts.current) return;
      pts.current = stamp;
    }
    if (next.latest && (next.latest.epoch !== previousLatest?.epoch || next.latest.pts_ns !== previousLatest.pts_ns)) {
      setSavedId(undefined); setSaveError(undefined);
    }
    if (next.active) { setProfile(next.profile); setPhrase(next.phrase); }
    else setStopError(undefined);
    setError(undefined);
    resultRef.current = next;
    setPreview(undefined); setResult(next); setMonitoring(next.active);
  }, []);
  const run = useCallback(async (fn: (signal: AbortSignal) => Promise<FastResult>) => {
    abort.current?.abort();
    const sequence = ++requestSequence.current;
    const controller = new AbortController(); abort.current = controller;
    setBusy(true); setPreview(undefined); setResult(undefined); setError(undefined);
    try { const value = await fn(controller.signal); if (!controller.signal.aborted && sequence === requestSequence.current) accept(value); }
    catch (e) { if (!controller.signal.aborted && sequence === requestSequence.current) { resultRef.current = undefined; setPreview(undefined); setResult(undefined); setError(e instanceof Error && 'status' in e ? Number(e.status) : 500); } }
    finally { if (abort.current === controller) { abort.current = undefined; if (sequence === requestSequence.current) setBusy(false); } }
  }, [accept]);
  useEffect(() => {
    const requestCounter = requestSequence;
    const pollCounter = pollSequence;
    return () => { ++requestCounter.current; ++pollCounter.current; clearTimeout(pollTimer.current); abort.current?.abort(); };
  }, [source]);
  useEffect(() => {
    const controller = new AbortController();
    const seq = requestSequence.current;
    void monitorStatus(source, controller.signal).then((status) => { if (!controller.signal.aborted && seq === requestSequence.current && status.active) accept(status); }).catch((e: unknown) => {
      if (!controller.signal.aborted && seq === requestSequence.current) setError(e instanceof Error && 'status' in e ? Number(e.status) : 500);
    });
    return () => { controller.abort(); };
  }, [source, accept]);
  useEffect(() => {
    if (!monitoring || busy) return;
    const stopped = (): boolean => controller.signal.aborted;
    let pending = false;
    const controller = new AbortController();
    const pollId = ++pollSequence.current;
    const poll = async (): Promise<void> => {
      if (pending || stopped()) return;
      if (!document.hidden) {
        pending = true;
        try {
          const status = await monitorStatus(source, controller.signal);
          if (!stopped() && pollId === pollSequence.current) accept(status);
        } catch (e) { if (!stopped()) setError(e instanceof Error && 'status' in e ? Number(e.status) : 500); }
        finally { pending = false; }
      }
      if (!stopped() && pollId === pollSequence.current) pollTimer.current = setTimeout(() => { void poll(); }, document.hidden ? 5000 : 250);
    };
    const visibility = (): void => { clearTimeout(pollTimer.current); if (!document.hidden) void poll(); };
    document.addEventListener('visibilitychange', visibility);
    void poll();
    const cleanupPollSequence = pollSequence;
    return () => { controller.abort(); clearTimeout(pollTimer.current); ++cleanupPollSequence.current; document.removeEventListener('visibilitychange', visibility); };
  }, [monitoring, busy, source, accept]);
  const start = async (): Promise<void> => {
    setRunning(true);
    await run((signal) => monitorStart(source, profile, phrase, signal));
    setRunning(false);
  };
  const stop = async (): Promise<void> => {
    // A source writer may view a monitor but only its owner or an admin can stop it.
    const controller = new AbortController();
    abort.current = controller;
    ++requestSequence.current;
    ++pollSequence.current;
    setBusy(true);
    setStopError(undefined);
    try {
      const value = await monitorStop(source, controller.signal);
      if (!controller.signal.aborted) accept(value);
    } catch (err) {
      if (!controller.signal.aborted) setStopError(err instanceof Error && 'status' in err ? Number(err.status) : 500);
    } finally {
      if (abort.current === controller) { abort.current = undefined; setBusy(false); }
    }
  };
  const saveLatest = async (): Promise<void> => {
    if (!result?.latest) return;
    const latest = result.latest;
    setSaveError(undefined);
    const controller = new AbortController();
    setSaving(true);
    try { setSavedId(await monitorSave(source, latest.epoch, latest.pts_ns, controller.signal)); }
    catch (e) { setSavedId(undefined); setSaveError(e instanceof Error && 'status' in e ? Number(e.status) : 500); }
    finally { setSaving(false); }
  };
  const newest = result?.latest;
  const stale = newest !== undefined && now - newest.utc_ms > 3000;
  return <section className="rounded-lg border bg-card p-4" aria-label={t`Fast vision`}>
    <h2 className="text-lg font-semibold"><Trans>Fast vision · GPU</Trans> · <bdi>{source}</bdi></h2>
    <p className="text-sm text-muted-foreground"><Trans>Live detects objects. People adds masks. News, Sport, Compliance and phrase alerts also read text and can take longer.</Trans></p>
    <div className="mt-3 flex flex-wrap items-end gap-2">
      <label htmlFor="vision-fast-profile" className="grid gap-1 text-sm"><Trans>Profile</Trans><select id="vision-fast-profile" value={profile} disabled={monitoring || busy} onChange={(e) => { const value = profiles.find((item) => item === e.target.value); if (value) setProfile(value); }} className="rounded-md border bg-background px-3 py-2">
        <option value="live">{t`Live`}</option>
        <option value="people">{t`People`}</option>
        <option value="news">{t`News`}</option>
        <option value="sport">{t`Sport`}</option>
        <option value="compliance">{t`Compliance`}</option>
      </select></label>
      <label htmlFor="vision-fast-phrase" className="grid gap-1 text-sm"><Trans>Alert phrase (optional)</Trans><Input id="vision-fast-phrase" value={phrase} disabled={monitoring || busy} onChange={e => { setPhrase(e.target.value); }} /></label>
      {!monitoring ? <>
        <Button disabled={busy || running} onClick={() => void run(signal => fastInspect(source, profile, phrase, signal, frame => { if (!signal.aborted) setPreview(frame); }))}><Trans>Inspect frame</Trans></Button>
        <Button disabled={busy || running} variant="outline" onClick={() => void start()}><Trans>Start server monitor</Trans></Button>
      </> : <Button disabled={busy} variant="destructive" onClick={() => void stop()}><Trans>Stop server monitor</Trans></Button>}
    </div>
    <p className="mt-2 text-sm text-muted-foreground"><Trans>The server monitor continues after you close this tab. Stop it here when finished.</Trans></p>
    <QuickCaption source={source} />
    {stopError !== undefined && <p role="alert">{stopError === 403 ? <Trans>Only the monitor owner or an administrator can stop it.</Trans> : <Trans>Could not confirm that the monitor stopped. Check its status.</Trans>} ({stopError})</p>}
    {busy && <p role="status" className="mt-2 text-sm"><Trans>Requesting latest vision result…</Trans></p>}
    {error !== undefined && <p role="alert" className="mt-2 text-sm text-destructive">{error === 503 ? <Trans>Vision model is unavailable or not configured.</Trans> : <Trans>Fast vision request failed. Retry when the source is available.</Trans>} ({error}) <Button size="sm" variant="outline" onClick={() => void run(signal => monitoring ? monitorStatus(source, signal) : fastInspect(source, profile, phrase, signal))}><Trans>Retry</Trans></Button></p>}
      {result && (result.active || newest) && <>
      <p role="status" className="mt-3 text-sm">{monitoring ? <Trans>Server monitor active</Trans> : <Trans>One-shot inspection</Trans>} · {newest ? <><Trans>Updated</Trans> <time dateTime={new Date(newest.utc_ms).toISOString()}>{new Date(newest.utc_ms).toLocaleTimeString()}</time>{stale && <strong className="ms-2 text-amber-700"><Trans>Stale frame</Trans></strong>} · {newest.events.join(' · ') || <Trans>No events</Trans>}</> : <Trans>Waiting for the first frame</Trans>} {newest?.alert && <strong className="text-destructive"><Trans>Alert</Trans></strong>}</p>
      {newest?.description && <p className="mt-2 rounded-md bg-muted p-3">{newest.description}</p>}
      {monitoring && newest && <div className="mt-2 flex flex-wrap items-center gap-2">
        <Button size="sm" variant="outline" disabled={savedId !== undefined || saving} onClick={() => void saveLatest()}><Trans>Save monitor metadata</Trans></Button>
        {savedId !== undefined && <span role="status"><Trans>Saved for semantic search</Trans> · {savedId}</span>}
        {saveError !== undefined && <span role="alert" className="text-sm text-destructive">{saveError === 409 ? <Trans>This frame is no longer available. No metadata was saved.</Trans> : <Trans>Could not save monitor metadata.</Trans>}{' '}({saveError})</span>}
      </div>}
      {newest && <ul className="mt-2 flex flex-wrap gap-2 text-sm">{newest.objects.map((o,i)=><li key={`${String(o.track_id ?? '')}-${String(i)}`} className="rounded border px-2 py-1">{o.label} · {Math.round(o.score*100)}%</li>)}{newest.text.map((t,i)=><li key={`text-${String(i)}`} className="rounded border border-dashed px-2 py-1">“{t.text}”</li>)}</ul>}
    </>}
    <LiveFrame result={result} preview={preview} />
    {result?.diagnostics && <details className="mt-3 text-sm"><summary className="cursor-pointer"><Trans>Model diagnostics</Trans></summary><dl className="mt-2 grid grid-cols-2 gap-2">{Object.entries(result.diagnostics).map(([key,value])=><div key={key}><dt className="text-muted-foreground">{key.replaceAll('_',' ')}</dt><dd>{String(value)}</dd></div>)}</dl></details>}
  </section>;
}
