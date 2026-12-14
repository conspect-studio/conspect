// Scheduled fill-refresh status (issue #472): shown in the Windy fill dialog
// and on each media-player card. Reads `GET /api/v1/media/fills/{id}/refresh`
// (per-object authorized server-side); renders nothing when the fill has no
// schedule or the status cannot be read.
import { useState, type JSX } from 'react';
import { Trans, useLingui } from '@lingui/react/macro';
import { Loader2, RefreshCw } from 'lucide-react';

import { useDeleteFillRefresh, useFillRefresh } from '../api/web-captureQueries';
import type { FillRefreshStatus } from '../api/web-captureQueries';

function when(value: string | null | undefined): string {
  if (value === null || value === undefined) return '—';
  const date = new Date(value);
  return Number.isNaN(date.getTime()) ? value : `${date.toISOString().slice(11, 19)} UTC`;
}

/** Pure presentation of one fill's refresh status. */
export function FillRefreshSummary({ status }: { readonly status: FillRefreshStatus }): JSX.Element {
  const { t } = useLingui();
  const phase =
    status.phase === 'capturing' ? t`capturing` : status.phase === 'loading' ? t`loading new clip` : t`idle`;
  return (
    <div role="status" aria-label={t`Scheduled refresh`} className="rounded-md border p-2 text-xs">
      <p className="flex items-center gap-1 font-medium">
        {status.in_flight ? (
          <Loader2 className="size-3 animate-spin" aria-hidden="true" />
        ) : (
          <RefreshCw className="size-3" aria-hidden="true" />
        )}
        <Trans>Refreshes every {status.minutes} min</Trans> · {phase}
      </p>
      <p className="text-muted-foreground">
        <Trans>Next</Trans>: {status.in_flight ? '—' : when(status.next_due)} · <Trans>Last success</Trans>:{' '}
        {when(status.last_success_at)}
        {status.last_artifact_id !== null && status.last_artifact_id !== undefined ? (
          <>
            {' '}
            · <code className="break-all">{status.last_artifact_id}</code>
          </>
        ) : null}
      </p>
      {status.update_pending ? (
        <p className="text-muted-foreground">
          <Trans>Updated schedule applies after the current refresh finishes.</Trans>
        </p>
      ) : null}
      {!status.persistent ? (
        <p className="text-amber-700 dark:text-amber-400">
          <Trans>Not kept across a server restart — declare it in [[media_fill]] to make it permanent.</Trans>
        </p>
      ) : null}
      {status.last_error !== null && status.last_error !== undefined ? (
        <p className="text-destructive">
          <Trans>Last refresh failed (previous clip kept)</Trans>: {status.last_error}
          {status.consecutive_failures > 1 ? ` ×${String(status.consecutive_failures)}` : ''}
        </p>
      ) : null}
    </div>
  );
}

/** Keep scheduled replacement consequences beside the deck, not in a settings menu. */
export function FillRefreshStatusBadge({
  fillId,
  onManage,
  identityEpoch,
}: {
  readonly identityEpoch: number;
  readonly fillId: string;
  readonly onManage: () => void;
}): JSX.Element | null {
  const status = useFillRefresh(fillId, { identityEpoch });
  const stop = useDeleteFillRefresh({ identityEpoch });
  const [confirm, setConfirm] = useState(false);
  const schedule = status.data;
  if (!schedule)
    return status.isError ? (
      <section role="alert">
        <Trans>Schedule status unavailable. Check before replacing the clip.</Trans>
      </section>
    ) : null;
  return (
    <section>
      <div className="vt-warning">
        <FillRefreshSummary status={schedule} />
        <p>
          {schedule.then === 'resume' ? (
            <Trans>Replaces the clip and starts playback.</Trans>
          ) : (
            <Trans>Replaces the clip and cues it.</Trans>
          )}
        </p>
      </div>
      {schedule.source === 'api' ? (
        <>
          <div className="vt-prepare">
            <button type="button" onClick={onManage}>
              <Trans>Manage…</Trans>
            </button>
            <button
              type="button"
              className="vt-stop"
              onClick={() => {
                setConfirm(true);
              }}
            >
              <Trans>Stop refresh…</Trans>
            </button>
          </div>
          {confirm ? (
            <div role="group" className="vt-warning">
              <p>
                <Trans>Stop scheduled updates on {schedule.player}? This does not stop playback.</Trans>
              </p>
              <div className="vt-prepare">
                <button
                  type="button"
                  onClick={() => {
                    setConfirm(false);
                  }}
                >
                  <Trans>Cancel</Trans>
                </button>
                <button
                  className="vt-stop"
                  type="button"
                  disabled={stop.isPending}
                  onClick={() => {
                    stop.mutate(
                      { fillId },
                      {
                        onSuccess: () => {
                          setConfirm(false);
                        },
                      },
                    );
                  }}
                >
                  <Trans>Stop schedule</Trans>
                </button>
              </div>
              {stop.isError ? (
                <p role="alert">
                  <Trans>Could not stop the schedule.</Trans>
                </p>
              ) : null}
            </div>
          ) : null}
        </>
      ) : (
        <p>
          <Trans>Managed by configuration</Trans>
        </p>
      )}
    </section>
  );
}
