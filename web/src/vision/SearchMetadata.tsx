import { useEffect, useRef, useState } from 'react';
import type { JSX } from 'react';
import { Trans, useLingui } from '@lingui/react/macro';
import { Button } from '../components/ui/button';
import { Input } from '../components/ui/input';
import { clearMetadata, getMetadata, searchMetadata } from './api';
import type { Detail, Hit } from './api';
import { RecordView } from './RecordView';

interface Props {
  readonly source: string;
}

function dateToMs(value: string): number | undefined {
  if (!value) return undefined;
  const parsed = new Date(`${value}Z`);
  return Number.isNaN(parsed.getTime()) ? undefined : parsed.getTime();
}

function timeLabel(ms: number): string {
  return `${new Date(ms).toISOString().slice(0, 19).replace('T', ' ')} UTC`;
}

export function SearchMetadata({ source }: Props): JSX.Element {
  const { t } = useLingui();
  const [query, setQuery] = useState('');
  const [semantic, setSemantic] = useState(true);
  const [start, setStart] = useState('');
  const [end, setEnd] = useState('');
  const [hits, setHits] = useState<Hit[]>([]);
  const [details, setDetails] = useState<Record<number, Detail>>({});
  const [expanded, setExpanded] = useState<number | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState(false);
  const [dateError, setDateError] = useState(false);
  const cancel = useRef<HTMLButtonElement>(null);
  const deleteButton = useRef<HTMLButtonElement>(null);
  const [confirmDelete, setConfirmDelete] = useState(false);
  const [deleting, setDeleting] = useState(false);
  const [notice, setNotice] = useState('');
  const active = useRef<AbortController | null>(null);

  useEffect(
    () => () => {
      active.current?.abort();
    },
    [source],
  );

  useEffect(() => { if (confirmDelete) cancel.current?.focus(); }, [confirmDelete]);
  const closeDialog = (): void => { setConfirmDelete(false); deleteButton.current?.focus(); };
  useEffect(() => {
    if (!confirmDelete || deleting) return;
    const escape = (event: KeyboardEvent): void => {
      if (event.key === 'Escape') { setConfirmDelete(false); deleteButton.current?.focus(); }
    };
    document.addEventListener('keydown', escape);
    return () => { document.removeEventListener('keydown', escape); };
  }, [confirmDelete, deleting]);
  const runSearch = async (): Promise<void> => {
    if (deleting) return;
    setHits([]);
    const startMs = dateToMs(start);
    const endMs = dateToMs(end);
    if (
      (start && startMs === undefined) ||
      (end && endMs === undefined) ||
      (startMs !== undefined && endMs !== undefined && startMs > endMs)
    ) {
      setDateError(true);
      return;
    }
    setDateError(false);
    active.current?.abort();
    const controller = new AbortController();
    active.current = controller;
    setLoading(true);
    setError(false);
    setNotice('');
    setExpanded(null);
    setDetails({});
    try {
      const result = await searchMetadata(source, query.trim(), semantic, startMs, endMs, controller.signal);
      if (!controller.signal.aborted) setHits(result);
    } catch {
      if (!controller.signal.aborted) setError(true);
    } finally {
      if (!controller.signal.aborted) setLoading(false);
    }
  };

  const toggleDetails = async (hit: Hit): Promise<void> => {
    if (deleting || loading) return;
    if (expanded === hit.id) {
      setExpanded(null);
      return;
    }
    active.current?.abort();
    const controller = new AbortController();
    active.current = controller;
    setExpanded(hit.id);
    setNotice('');
    if (details[hit.id]) return;
    try {
      const detail = await getMetadata(source, hit.id, controller.signal);
      if (!controller.signal.aborted) setDetails((current) => ({ ...current, [hit.id]: detail }));
    } catch {
      if (!controller.signal.aborted) {
        setExpanded(null);
        setNotice(t`Could not load this metadata record.`);
      }
    }
  };

  const exportJson = (detail: Detail): void => {
    const blob = new Blob([JSON.stringify(detail, null, 2)], { type: 'application/json' });
    const url = URL.createObjectURL(blob);
    const link = document.createElement('a');
    link.href = url;
    link.download = `vision-metadata-${String(detail.id)}.json`;
    link.click();
    URL.revokeObjectURL(url);
  };

  const deleteMetadata = async (): Promise<void> => {
    active.current?.abort();
    const controller = new AbortController();
    active.current = controller;
    setDeleting(true);
    setLoading(false);
    try {
      const count = await clearMetadata(source, controller.signal);
      if (controller.signal.aborted) return;
      setHits([]);
      setDetails({});
      setExpanded(null);
      closeDialog();
      setNotice(t`Deleted ${String(count)} metadata entries for ${source}.`);
    } catch {
      if (!controller.signal.aborted) setNotice(t`Could not delete metadata for this source.`);
    } finally {
      if (!controller.signal.aborted) setDeleting(false);
    }
  };

  return (
    <section className="space-y-4" aria-label={t`Search metadata`}>
      <form
        className="grid gap-3 sm:grid-cols-2 lg:grid-cols-[minmax(14rem,2fr)_minmax(9rem,1fr)_auto]"
        onSubmit={(event) => {
          event.preventDefault();
          void runSearch();
        }}
      >
        <div className="space-y-1 text-sm">
          <label htmlFor="vision-search-query">
            <Trans>Search descriptions and text</Trans>
          </label>
          <Input
            id="vision-search-query"
            maxLength={256}
            value={query}
            onChange={(event) => {
              setQuery(event.target.value);
            }}
          />
        </div>
        <div className="space-y-1 text-sm">
          <label htmlFor="vision-search-mode">
            <Trans>Mode</Trans>
          </label>
          <select
            id="vision-search-mode"
            className="block h-9 w-full rounded-md border border-input bg-background px-2"
            value={semantic ? 'semantic' : 'literal'}
            onChange={(event) => {
              setSemantic(event.target.value === 'semantic');
            }}
          >
            <option value="semantic">{t`Semantic + text`}</option>
            <option value="literal">{t`Literal text`}</option>
          </select>
        </div>
        <div className="flex items-end">
          <Button type="submit" disabled={loading || deleting}>
            <Trans>Search</Trans>
          </Button>
        </div>
      </form>

      <div className="space-y-4 rounded-lg border bg-card p-4">
        <div className="grid gap-3 sm:grid-cols-[minmax(10rem,1fr)_minmax(10rem,1fr)_auto] sm:items-end">
          <div className="space-y-1 text-sm">
            <label htmlFor="vision-search-from">
              <Trans>From · UTC</Trans>
            </label>
            <Input
              id="vision-search-from"
              type="datetime-local"
              value={start}
              onChange={(event) => {
                setStart(event.target.value);
              }}
              aria-label={t`From · UTC`}
            />
          </div>
          <div className="space-y-1 text-sm">
            <label htmlFor="vision-search-until">
              <Trans>Until · UTC</Trans>
            </label>
            <Input
              id="vision-search-until"
              type="datetime-local"
              value={end}
              onChange={(event) => {
                setEnd(event.target.value);
              }}
              aria-label={t`Until · UTC`}
            />
          </div>
          <Button
            type="button"
            variant="outline"
            onClick={() => {
              setStart('');
              setEnd('');
            }}
          >{t`All dates`}</Button>
        </div>
        {dateError && (
          <p role="alert" className="text-sm text-destructive">
            <Trans>Enter valid dates. The start date must not be after the end date.</Trans>
          </p>
        )}
        <p className="text-sm text-muted-foreground" aria-live="polite">
          {loading ? (
            <Trans>Searching metadata…</Trans>
          ) : error ? (
            <>
              <strong role="alert" className="vision-error">
                <Trans>Search failed.</Trans>
              </strong>{' '}
              <Trans>Check server availability.</Trans>
            </>
          ) : (
            <>
              <strong>
                <Trans>Results: {hits.length}</Trans>
              </strong>{' '}
              · <Trans>Ranked by relevance, not confidence · No recordings attached</Trans>
            </>
          )}
        </p>
        {error && (
          <Button
            type="button"
            variant="outline"
            onClick={() => {
              void runSearch();
            }}
          >
            <Trans>Retry search</Trans>
          </Button>
        )}
        {!loading && !error && hits.length === 0 && (
          <p>
            <strong>
              <Trans>No matches.</Trans>
            </strong>{' '}
            <Trans>Try a broader phrase or select All dates.</Trans>
          </p>
        )}
        <ul className="divide-y divide-border">
          {hits.map((hit) => (
            <li key={`${hit.source}:${String(hit.id)}`} className="space-y-3 py-4">
              <div className="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
                <div className="min-w-0">
                  <p className="text-sm text-primary">
                    <bdi dir="ltr">{timeLabel(hit.utc_ms)}</bdi> · <bdi>{hit.source}</bdi>
                  </p>
                  <h3 dir="auto" className="break-words font-semibold">{hit.summary.split('. OCR:')[0]?.split('. Objects:')[0]?.slice(0, 150)}</h3>
                  {hit.summary.includes('. OCR:') && <p dir="auto" className="break-words text-sm">{hit.summary.split('. OCR:')[1]?.split('. ')[0]?.slice(0, 120)}</p>}

                </div>
                <Button
                  type="button"
                  variant="outline"
                  aria-expanded={expanded === hit.id}
                  onClick={() => {
                    void toggleDetails(hit);
                  }}
                >
                  {expanded === hit.id ? t`Hide details` : t`Show details`} ·{' '}
                  {new Date(hit.utc_ms).toISOString().slice(11, 19)}
                </Button>
              </div>
              {expanded === hit.id && (
                <div className="space-y-3 border-l-4 border-primary bg-muted/50 p-3">
                  {(() => {
                    const detail = details[hit.id];
                    return detail ? (
                      <>
                        <p className="font-semibold">
                          <Trans>Selected metadata</Trans>
                        </p>
                        <RecordView record={detail.record} />
                        <dl className="grid grid-cols-[auto_1fr] gap-x-3 text-sm">
                          <dt>
                            <Trans>Epoch</Trans>
                          </dt>
                          <dd dir="ltr" className="break-all">{detail.epoch}</dd>
                          <dt>
                            <Trans>Picture PTS</Trans>
                          </dt>
                          <dd><bdi dir="ltr">{detail.pts_ns} ns</bdi></dd>
                        </dl>
                        <Button
                          type="button"
                          variant="outline"
                          onClick={() => {
                            exportJson(detail);
                          }}
                        >
                          <Trans>Export JSON metadata</Trans>
                        </Button>
                      </>
                    ) : (
                      <p role="status">
                        <Trans>Loading full metadata record…</Trans>
                      </p>
                    );
                  })()}
                </div>
              )}
            </li>
          ))}
        </ul>
      </div>

      <div className="flex flex-col gap-3 text-sm text-muted-foreground sm:flex-row sm:items-center sm:justify-between">
        <p>
          <Trans>Server-wide · Oldest metadata expires at 2,048 entries or 64 MiB · No frames saved</Trans>
        </p>
        <Button
          type="button"
          ref={deleteButton}
          variant="outline"
          onClick={() => {
            setConfirmDelete(true);
          }}
        >
          <Trans>Delete {source} metadata…</Trans>
        </Button>
      </div>
      {notice && <p role="status">{notice}</p>}
      {confirmDelete && (
        <div
          role="alertdialog"
          aria-modal="false"
          aria-labelledby="delete-title"
          className="space-y-3 rounded-lg border border-destructive p-4"
        >
          <h3 id="delete-title" className="font-semibold">
            <Trans>Delete metadata for {source}?</Trans>
          </h3>
          <p>
            <Trans>
              This deletes metadata for this source only. It does not delete recordings or frames.
            </Trans>
          </p>
          <div className="flex gap-2">
            <Button
              type="button"
              variant="destructive"
              disabled={deleting}
              onClick={() => {
                void deleteMetadata();
              }}
            >
              <Trans>Delete metadata</Trans>
            </Button>
            <Button
              type="button"
              ref={cancel}
              disabled={deleting}
              variant="outline"
              onClick={() => {
                closeDialog();
              }}
            >
              <Trans>Cancel</Trans>
            </Button>
          </div>
        </div>
      )}
    </section>
  );
}
