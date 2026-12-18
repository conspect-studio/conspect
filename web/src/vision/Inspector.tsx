import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import type { JSX } from 'react';
import { Trans, useLingui } from '@lingui/react/macro';
import { Button } from '../components/ui/button';
import { Input } from '../components/ui/input';
import { inspect, saveInspection } from './api';
import type { Inspection } from './api';
import { Overlay } from './Overlay';
import { RecordView } from './RecordView';

interface Alert {
  key: string;
  utc: number;
  message: string;
}
interface OverlayToggleProps {
  disabled?: boolean;
  label: string;
  checked: boolean;
  onChange: (value: boolean) => void;
}
function OverlayToggle({ label, checked, onChange, disabled }: OverlayToggleProps): JSX.Element {
  const id = `vision-toggle-${label.toLowerCase().replaceAll(' ', '-')}`;
  return (
    <label htmlFor={id} className="flex items-center gap-2 rounded-md border px-3 py-2">
      <input
        id={id}
        type="checkbox"
        disabled={disabled}
        checked={checked}
        onChange={(e) => {
          onChange(e.target.checked);
        }}
      />
      {label}
    </label>
  );
}

// Revoke each URL when its owner changes. Never pair a previous URL with new boxes.
function FrozenPicture({ jpeg }: { jpeg: Inspection['jpeg'] }): JSX.Element {
  const { t } = useLingui();
  const ref = useRef<HTMLImageElement>(null);
  useEffect(() => {
    const node = ref.current;
    if (!node) return;
    const url = typeof jpeg === 'string' ? `data:image/jpeg;base64,${jpeg}` : URL.createObjectURL(jpeg);
    node.src = url;
    return () => {
      node.removeAttribute('src');
      if (typeof jpeg !== 'string') URL.revokeObjectURL(url);
    };
  }, [jpeg]);
  return <img ref={ref} alt={t`Frozen inspection frame`} className="block h-auto w-full" />;
}

export function Inspector({
  source,
  onLock,
}: {
  source: string;
  onLock: (locked: boolean) => void;
}): JSX.Element {
  const { t } = useLingui();
  const [skipOcr, setSkipOcr] = useState(false);
  const [fields, setFields] = useState(false);
  const [language, setLanguage] = useState('en');
  const [labels, setLabels] = useState('');
  const [frame, setFrame] = useState<Inspection>();
  const [preview, setPreview] = useState<Blob>();
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<number>();
  const [boxes, setBoxes] = useState(true);
  const [masks, setMasks] = useState(false);
  const [textRegions, setTextRegions] = useState(false);
  const [selected, setSelected] = useState<number>();
  const [interval, setInterval] = useState(15);
  const [phrase, setPhrase] = useState('');
  const [stopped, setStopped] = useState<{ at: number; reason: 'manual' | 'hidden' | 'error' }>();
  const [watching, setWatching] = useState(false);
  const [lastTime, setLastTime] = useState<number>();
  const [alerts, setAlerts] = useState<Alert[]>([]);
  const active = useRef<AbortController | undefined>(undefined);
  const retryable = useRef(false);
  const seen = useRef(new Set<string>());
  const [busy, setBusy] = useState(false);
  const locked = saving || watching || busy;
  const labelList = useMemo(
    () => [
      ...new Set(
        labels
          .split(/[,،]/u)
          .map((v) => v.trim())
          .filter(Boolean),
      ),
    ],
    [labels],
  );
  const validLabels =
    labelList.length <= 8 && labelList.every((label) => new TextEncoder().encode(label).length <= 48);
  const sample = useCallback(
    async (save: boolean): Promise<Inspection | undefined> => {
      if (active.current) return undefined;
      const controller = new AbortController();
      active.current = controller;
      retryable.current = false;
      setError(undefined);
      setBusy(true);
      if (!save) setFrame(undefined);
      // Capture can take 4.5 s, then the broker allows 47 s. Include network slack.
      const deadline = window.setTimeout(() => {
        if (active.current !== controller || controller.signal.aborted) return;
        controller.abort();
        active.current = undefined;
        setBusy(false);
        setPreview(undefined);
        setFrame(undefined);
        setError(504);
        if (save) {
          setWatching(false);
          setStopped({ at: Date.now(), reason: 'error' });
        }
      }, 60_000);
      try {
        const value = await inspect(source, labelList, save, controller.signal, fields, language, (jpeg) => {
          if (controller.signal.aborted) return;
          setFrame(undefined);
          setPreview(jpeg);
        }, !save && !fields && skipOcr);
        if (controller.signal.aborted) return undefined;
        setSelected(undefined);
        setFrame(value);
        if (save) setLastTime(value.utc_ms);
        return value;
      } catch (err) {
        if (!controller.signal.aborted) {
          retryable.current = err instanceof Error && 'status' in err && (err.status === 429 || err.status === 409);
          setError(
            err instanceof Error && 'status' in err && typeof err.status === 'number' ? err.status : 500,
          );
          setFrame(undefined);
        }
        return undefined;
      } finally {
        window.clearTimeout(deadline);
        if (active.current === controller) {
          setPreview(undefined);
          active.current = undefined;
          setBusy(false);
        }
      }
    },
    [labelList, source, fields, language, skipOcr],
  );
  const stop = useCallback((reason: 'manual' | 'hidden') => {
    setPreview(undefined);
    if (watching) setStopped({ at: Date.now(), reason });
    active.current?.abort();
    active.current = undefined;
    setWatching(false);
    setBusy(false);
  }, [watching]);
  useEffect(() => {
    const hide = (): void => {
      if (document.hidden && watching) stop('hidden');
    };
    document.addEventListener('visibilitychange', hide);
    const exit = (): void => { stop('hidden'); };
    window.addEventListener('pagehide', exit);
    return () => {
      document.removeEventListener('visibilitychange', hide);
      window.removeEventListener('pagehide', exit);
    };
  }, [stop, watching]);
  useEffect(() => {
    onLock(locked);
  }, [locked, onLock]);
  useEffect(
    () => () => {
      active.current?.abort();
      onLock(false);
    },
    [onLock, source],
  );
  useEffect(() => {
    if (!watching) return;
    let timer: ReturnType<typeof setTimeout>;
    let cancelled = false;
    let missed = 0;
    const tick = async (): Promise<void> => {
      const result = await sample(true);
      if (cancelled) return;
      if (!result && retryable.current && ++missed < 3) {
        timer = setTimeout(() => { void tick(); }, interval * 1000);
        return;
      }
      if (!result) {
        setStopped({ at: Date.now(), reason: 'error' });
        setWatching(false);
        return;
      }
      missed = 0;
      const q = phrase.trim().toLocaleLowerCase();
      if (q) {
        const content = [
          result.record.summary,
          ...result.record.objects.map((o) => o.name),
          ...result.record.text.map((x) => x.string),
        ]
          .join(' ')
          .toLocaleLowerCase();
        const key = `phrase:${q}`;
        if (content.includes(q) && !seen.current.has(key)) {
          seen.current.add(key);
          setAlerts((prev) => [{ key, utc: result.utc_ms, message: q }, ...prev].slice(0, 20));
        }
        if (!content.includes(q)) seen.current.delete(key);
      }
      timer = setTimeout(() => {
        void tick();
      }, interval * 1000);
    };
    void tick();
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  }, [watching, interval, phrase, sample]);
  const date = (ms: number): string => new Date(ms).toISOString().slice(0, 19).replace('T', ' ');
  const image = frame?.jpeg ?? preview;
  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-end gap-3">
        <label htmlFor="vision-class-choices" className="grid gap-1 text-sm">
          <Trans>Class choices (optional)</Trans>
          <Input
            id="vision-class-choices"
            aria-label={t`Class choices`}
            value={labels}
            disabled={locked}
            onChange={(e) => {
              setLabels(e.target.value);
            }}
            placeholder={t`Sports, Studio, Graphic`}
          />
        </label>
        <label className="grid gap-1 text-sm">
          <Trans>Description language</Trans>
          <select
            className="h-9 rounded-md border bg-background px-2"
            disabled={locked}
            value={language}
            onChange={(e) => {
              setLanguage(e.target.value);
            }}
          >
            {['en', 'de', 'fr', 'es', 'it', 'nl', 'pl'].map((code) => (
              <option key={code} value={code}>
                {new Intl.DisplayNames([code], { type: 'language' }).of(code)}
              </option>
            ))}
          </select>
        </label>
        <OverlayToggle
          disabled={locked}
          label={t`Extract headline and people count`}
          checked={fields}
          onChange={(value) => {
            if (!locked) setFields(value);
          }}
        />
        <OverlayToggle
          disabled={locked || fields}
          label={t`Skip text for faster manual inspection`}
          checked={!fields && !watching && skipOcr}
          onChange={setSkipOcr}
        />
        <Button
          onClick={() => {
            void sample(false);
          }}
          disabled={locked || !validLabels}
        >
          {busy && !watching ? <Trans>Inspecting in depth…</Trans> : <Trans>Inspect in depth · slow</Trans>}
        </Button>
        {frame && (
          <Button
            variant="outline"
            disabled={locked || frame.id !== null}
            onClick={() => {
              void (async () => {
                setError(undefined);
                setSaving(true);
                const c = new AbortController();
                active.current = c;
                try {
                  const id = await saveInspection(source, frame.token, c.signal);
                  setFrame((prev) => (prev ? { ...prev, id } : prev));
                } catch (err) {
                  if (!c.signal.aborted) {
                    const status = err instanceof Error && 'status' in err && typeof err.status === 'number' ? err.status : 500;
                    if (status !== 429) setFrame(undefined);
                    setError(status);
                  }
                } finally {
                  setSaving(false);
                  if (active.current === c) active.current = undefined;
                }
              })();
            }}
          >
            {saving ? <Trans>Saving metadata…</Trans> : frame.id !== null ? <Trans>Saved</Trans> : <Trans>Save metadata</Trans>}
          </Button>
        )}
      </div>
      {!busy && !error && !frame && validLabels && (
        <p className="text-sm text-muted-foreground">
          <Trans>The picture from {source} appears first. Analysis follows on the same frame.</Trans>
        </p>
      )}
      {!validLabels && (
        <p role="alert" className="vision-error">
          <Trans>Choose at most eight short class names, up to 48 bytes each.</Trans>
        </p>
      )}
      {busy && (
        <p role="status" className="vision-progress">
          <Trans>Analysing the frozen frame on this server…</Trans>
        </p>
      )}
      {error && (
        <p role="alert" className="vision-error">
          {error === 504 ? (
            <Trans>Analysis timed out. Check the input and retry.</Trans>
          ) : error === 503 ? (
            <Trans>Local vision is unavailable. Check the worker with your administrator.</Trans>
          ) : error === 409 ? (
            <Trans>Waiting for a fresh frame. Check the input and retry.</Trans>
          ) : error === 429 ? (
            <Trans>Another analysis is running. Retry shortly.</Trans>
          ) : error === 403 ? (
            <Trans>You need operator access to inspect this input.</Trans>
          ) : (
            <Trans>Inspection failed. No stale frame is shown.</Trans>
          )}{' '}
          {!frame && <Button
            variant="outline"
            onClick={() => {
              void sample(false);
            }}
            disabled={locked}
          >
            <Trans>Retry</Trans>
          </Button>}
        </p>
      )}
      {stopped && <p className="vision-progress-static" role="status"><strong><Trans>Watch stopped</Trans></strong> · <bdi>{date(stopped.at)} UTC</bdi> · {stopped.reason === 'error' ? <Trans>Analysis failed</Trans> : stopped.reason === 'hidden' ? <Trans>Tab hidden</Trans> : <Trans>Stopped by operator</Trans>}</p>}
      {watching && (
        <div
          className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-primary bg-primary/5 p-3"
          role="status"
        >
          <strong>
            <Trans>
              Watching {source} · every {interval} s
            </Trans>
          </strong>
          <Button variant="destructive" onClick={() => { stop('manual'); }}>
            <Trans>Stop watch</Trans>
          </Button>
        </div>
      )}
      {image && (
        <div className="grid min-w-0 items-start gap-4 lg:grid-cols-[minmax(0,1.4fr)_minmax(18rem,1fr)]">
          <section className="min-w-0 rounded-lg border bg-card p-4">
            <div className="relative mx-auto w-full">
              <FrozenPicture jpeg={image} />
              {frame && <Overlay
                record={frame.record}
                width={1000}
                height={1000}
                boxes={boxes}
                masks={masks}
                textRegions={textRegions}
                selectedId={selected}
                onSelect={setSelected}
              />}
            </div>
            {frame && <>
            <p className="mt-3 text-sm text-muted-foreground">
              <Trans>
                Frozen · {frame.source} · Captured {date(frame.utc_ms)} UTC
              </Trans>
              {frame.id !== null && (
                <>
                  {' '}
                  · <Trans>Saved</Trans> ✓
                </>
              )}
            </p>
            <div className="mt-3 flex flex-wrap gap-2">
              <OverlayToggle label={t`Boxes`} checked={boxes} onChange={setBoxes} />
              <OverlayToggle label={t`Masks`} checked={masks} onChange={setMasks} />
              {!frame.record.ocr_skipped && <OverlayToggle label={t`Text regions`} checked={textRegions} onChange={setTextRegions} />}
            </div>
            </>}
          </section>
          {frame && <section className="min-w-0 rounded-lg border bg-card p-4 lg:max-h-[36rem] lg:overflow-y-auto">
            <p className="mb-3 text-sm text-muted-foreground"><Trans>Predictions can be wrong. Check attributes and labels against the frozen picture.</Trans></p>
            <h3 className="font-semibold">
              <Trans>Object selection</Trans>
            </h3>
            <div className="mt-2 flex flex-wrap gap-2">
              {frame.record.objects.map((o, i) => (
                <Button
                  key={i}
                  size="sm"
                  variant={selected === o.id ? 'default' : 'outline'}
                  aria-pressed={selected === o.id}
                  onClick={() => {
                    setSelected(selected === o.id ? undefined : o.id);
                  }}
                >
                  <bdi>{o.name} · {String(o.id)}</bdi>
                </Button>
              ))}
            </div>
            {frame.record.objects.find((o) => o.id === selected) && (
              <p className="mt-2">
                {Object.entries(frame.record.objects.find((o) => o.id === selected)?.attributes ?? {})
                  .map(([k, v]) => `${k}: ${v}`)
                  .join(' · ')}
              </p>
            )}
            <div className="mt-4 border-t pt-3">
              <RecordView record={frame.record} />
            </div>
          </section>}
        </div>
      )}
      <section className="rounded-lg border bg-card p-4">
        <div className="space-y-3">
          <h2 className="text-lg font-semibold">
            <Trans>Browser Watch · slow CPU</Trans> · <bdi>{source}</bdi>
          </h2>
          {watching ? (
            <span><Trans>Alert phrase (optional)</Trans>: <bdi>{phrase || "—"}</bdi></span>
          ) : (
            <div className="flex flex-wrap items-end gap-2">
              <label htmlFor="vision-interval" className="grid gap-1 text-sm">
                <Trans>Interval (10–300 seconds)</Trans>
                <Input
                  disabled={locked}
                  id="vision-interval"
                  type="number"
                  min={10}
                  max={300}
                  value={interval || ''}
                  onChange={(e) => {
                    setInterval(Number(e.target.value));
                  }}
                />
              </label>
              <label htmlFor="vision-alert-phrase" className="grid gap-1 text-sm">
                <Trans>Alert phrase (optional)</Trans>
                <Input
                  disabled={locked}
                  id="vision-alert-phrase"
                  value={phrase}
                  onChange={(e) => {
                    setPhrase(e.target.value);
                  }}
                />
              </label>
              <Button
                variant="outline"
                disabled={
                  locked || !validLabels || !Number.isInteger(interval) || interval < 10 || interval > 300
                }
                onClick={() => {
                  setLastTime(undefined);
                  setStopped(undefined);
                  setAlerts([]);
                  seen.current.clear();
                  setWatching(true);
                }}
              >
                <Trans>Start watch</Trans>
              </Button>
            </div>
          )}
        </div>
        {lastTime && (
          <p className="mt-3 text-sm">
            <Trans>Last sample {date(lastTime)} UTC</Trans>
          </p>
        )}
        {alerts.map((a, i) => (
          <p
            key={`${a.key}-${String(a.utc)}-${String(i)}`}
            className="vision-alert mt-2 font-semibold"
            role="status"
          >
            <Trans>
              Alert · {date(a.utc)} UTC · {a.message} detected
            </Trans>
          </p>
        ))}
        <p className="mt-3 text-sm text-muted-foreground">
          <Trans>
            Watch samples immediately and then at the selected interval; missed samples are not queued. Every
            sample saves metadata. Stop before changing source. Hiding the tab stops this watch. Alerts stay
            in this tab.
          </Trans>
        </p>
      </section>
    </div>
  );
}
